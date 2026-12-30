#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The scheduler with real agents on real connections, and tickets held by the
//! test in place of the proxy. Hours pass at once: the clock is the test's.

mod support;

use std::sync::Arc;
use std::time::Duration;

use deceneo_gateway::agent_link::{ConnectionId, LinkEvent};
use deceneo_gateway::routing::NodePhase;
use deceneo_gateway::scheduler::{
    ControlError, Release, ReplaceConfigError, SubmitError, WaitFailure, WaitState,
};
use deceneo_gateway::store::{NodeSession, Outcome};
use deceneo_gateway::usage::Usage;
use deceneo_proto::{
    Action, AgentMessage, Clock, Command, GatewayConfig, GatewayMessage, ManualClock,
    SignedCommand, TrafficClass, UnixMs,
};
use rusqlite::Connection;
use serde_json::{Value, json};
use support::*;
use tokio::time::sleep;

const START: UnixMs = UnixMs(1_800_000_000_000);

/// What is said of a call whose first attempt is not to go on.
const TAKEN_BACK: WaitState = WaitState::TakenBack { attempt: 1 };

/// Nobody answers there: these tests never send a call.
const NOWHERE: &str = "http://127.0.0.1:1";

fn one_node() -> Value {
    config(&[("node-a", NOWHERE.to_owned())])
}

/// A gateway whose time is the test's.
async fn start(config: Value) -> (Gateway, Arc<ManualClock>) {
    let clock = Arc::new(ManualClock::new(START));
    (setup(config, &clock).start().await, clock)
}

fn setup(config: Value, clock: &Arc<ManualClock>) -> Setup {
    let mut setup = Setup::new(config);
    setup.clock = clock.clone();
    setup
}

fn seconds(count: u64) -> Duration {
    Duration::from_secs(count)
}

/// Time for a few ticks: whatever was going to happen has happened.
async fn settle() {
    sleep(Duration::from_millis(30)).await;
}

async fn sessions(gateway: &Gateway) -> Vec<NodeSession> {
    let mut sessions = gateway.store.node_sessions(100).await.unwrap();
    sessions.reverse();
    sessions
}

/// The rows of a query on the database file, as text.
fn query(gateway: &Gateway, sql: &str) -> Vec<String> {
    let db = Connection::open(gateway.db()).unwrap();
    let mut statement = db.prepare(sql).unwrap();
    let rows = statement.query_map([], |row| row.get(0)).unwrap();
    rows.map(Result::unwrap).collect()
}

#[tokio::test]
async fn stale_link_events_are_ignored() {
    let (gateway, _) = start(one_node()).await;
    // The agent connects again before the old connection is known to be gone.
    let _old = gateway.agent("node-a", "boot-1").await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    let mut ticket = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    go(&mut ticket).await;

    let node = node_id("node-a");
    let links = gateway.scheduler.link_events();
    // The router numbers its connections from 1.
    for connection in [ConnectionId(1), ConnectionId(99)] {
        for event in [
            LinkEvent::Message {
                node: node.clone(),
                connection,
                message: AgentMessage::ShuttingDown {
                    reason: "stale".to_owned(),
                },
            },
            LinkEvent::Disconnected {
                node: node.clone(),
                connection,
                boot_id: "boot-1".to_owned(),
            },
        ] {
            links.send(event).await.unwrap();
        }
    }
    settle().await;
    let view = gateway.node("node-a").await;
    assert_eq!((view.phase, view.ready), (NodePhase::Online, true));
    assert_eq!(gateway.scheduler.snapshot().await.active.len(), 1);

    // The connection it has is listened to.
    agent.shutting_down().await;
    gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
}

/// The node announces a shutdown, is asked to stay, and neither leaves nor
/// takes it back. The gateway closes the connection to hear a new hello:
/// meanwhile the machine is up, and nobody must be told that all nodes have
/// failed.
#[tokio::test]
async fn close_link_gap_does_not_fail_calls() {
    let mut config = one_node();
    config["policy"] = json!({"wake_timeout_s": 60});
    let (gateway, clock) = start(config).await;
    for comes_back in [true, false] {
        let mut agent = gateway.online("node-a", "boot-1").await;
        agent.shutting_down().await;
        gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
        let mut ticket = gateway
            .submit("alice", TrafficClass::Interactive, "model-a")
            .await;
        state(&mut ticket, |state| *state == WaitState::Waking).await;

        clock.advance(seconds(61));
        assert!(matches!(agent.next().await, FromGateway::Closed(_)));
        clock.advance(seconds(34));
        settle().await;
        let view = gateway.node("node-a").await;
        assert_eq!((view.phase, view.held_off_until), (NodePhase::Waking, None));
        // One that arrives now waits too.
        let mut late = gateway
            .submit("alice", TrafficClass::Interactive, "model-a")
            .await;
        settle().await;
        assert_eq!(gateway.scheduler.snapshot().await.waiting.len(), 2);

        if comes_back {
            let _agent = gateway.online("node-a", "boot-1").await;
            go(&mut ticket).await;
            ticket.finish(Outcome::Ok, Usage::default());
            go(&mut late).await;
        } else {
            // It does not: then the node has failed, and that is the answer.
            clock.advance(seconds(2));
            for ticket in [&mut ticket, &mut late] {
                let state = state(ticket, |state| matches!(state, WaitState::Failed(_))).await;
                assert!(
                    matches!(state, WaitState::Failed(WaitFailure::Unservable { .. })),
                    "{state:?}"
                );
            }
        }
    }
}

#[tokio::test]
async fn preempted_call_does_not_expire_for_time_spent_running() {
    let mut config = one_node();
    config["policy"] = json!({"batch": {"max_wait_s": 100}});
    let (gateway, clock) = start(config).await;
    let mut batch = gateway
        .submit("batch", TrafficClass::Batch, "model-a")
        .await;
    clock.advance(seconds(30));
    let mut agent = gateway.online("node-a", "boot-1").await;
    go(&mut batch).await;

    clock.advance(seconds(3600));
    let mut interactive = gateway
        .submit("alice", TrafficClass::Interactive, "model-b")
        .await;
    state(&mut batch, |state| *state == TAKEN_BACK).await;
    // Until the proxy has let go, the call is still on the node.
    settle().await;
    let snapshot = gateway.scheduler.snapshot().await;
    assert_eq!((snapshot.active.len(), snapshot.waiting.len()), (1, 1));
    assert!(snapshot.active[0].preempting);
    assert!(!batch.deliver().await);
    batch.release(Release::TakenBack);
    go(&mut interactive).await;

    clock.advance(seconds(60));
    settle().await;
    // Before it ran and after, but not meanwhile.
    let waiting = gateway.scheduler.snapshot().await.waiting;
    assert_eq!(waiting[0].waited, seconds(30 + 60));
    interactive.finish(Outcome::Ok, Usage::default());
    agent.inference(true, &[]).await;
    go(&mut batch).await;
    clock.advance(seconds(3600));
    assert!(batch.deliver().await);
    batch.finish(Outcome::Ok, Usage::default());
    let record = &gateway.records().await[0];
    assert_eq!((record.outcome, record.preemptions), (Outcome::Ok, 1));

    // Time in the queue does count, all of it.
    let mut blocker = gateway
        .submit("alice", TrafficClass::Interactive, "model-b")
        .await;
    go(&mut blocker).await;
    let mut batch = gateway
        .submit("batch", TrafficClass::Batch, "model-a")
        .await;
    settle().await;
    clock.advance(seconds(100));
    let state = state(&mut batch, |state| matches!(state, WaitState::Failed(_))).await;
    assert_eq!(state, WaitState::Failed(WaitFailure::Expired));
}

/// The machine restarts between the moment a call is sent to it and the
/// moment whoever serves the call looks.
#[tokio::test]
async fn node_lost_before_go_is_read() {
    let (gateway, _) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut ticket = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    gateway.until_active(1).await;
    let _agent = gateway.online("node-a", "boot-2").await;
    // `Go` has been and gone. Nothing was sent, and that must be said.
    assert_eq!(within(ticket.next()).await, Some(TAKEN_BACK));
    settle().await;
    assert_eq!(gateway.scheduler.snapshot().await.active, []);
    // The second time it is already on its next attempt, which has nothing to
    // do with that.
    ticket.release(Release::TakenBack);
    ticket.release(Release::TakenBack);
    let again = state(&mut ticket, |state| matches!(state, WaitState::Go { .. })).await;
    assert!(
        matches!(again, WaitState::Go { attempt: 2, .. }),
        "{again:?}"
    );
    settle().await;
    assert_eq!(gateway.scheduler.snapshot().await.active.len(), 1);
    assert!(ticket.deliver().await);
    ticket.finish(Outcome::Ok, Usage::default());
    assert_eq!(gateway.record().await.outcome, Outcome::Ok);
}

/// A call that has used its second chance is preempted, and before it has let
/// go the machine restarts. It was leaving anyway: that is not a third try.
#[tokio::test]
async fn losing_the_node_does_not_fail_a_call_taken_back() {
    let (gateway, clock) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut batch = gateway
        .submit("batch", TrafficClass::Batch, "model-a")
        .await;
    go(&mut batch).await;
    batch.release(Release::ConnectionFailed);
    gateway.until_waiting(1).await;
    clock.advance(seconds(3));
    go(&mut batch).await;
    let mut interactive = gateway
        .submit("alice", TrafficClass::Interactive, "model-b")
        .await;
    let taken_back = WaitState::TakenBack { attempt: 2 };
    state(&mut batch, |state| *state == taken_back).await;
    let _agent = gateway.online("node-a", "boot-2").await;
    batch.release(Release::TakenBack);
    go(&mut interactive).await;
    interactive.finish(Outcome::Ok, Usage::default());
    go(&mut batch).await;
}

/// A call that goes back to the queue finds the place it had.
#[tokio::test]
async fn requeued_call_keeps_its_place() {
    let (gateway, clock) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let class = TrafficClass::Interactive;
    let mut first = gateway.submit("alice", class, "model-a").await;
    go(&mut first).await;
    let mut second = gateway.submit("alice", class, "model-b").await;
    let mut third = gateway.submit("alice", class, "model-a").await;
    gateway.until_waiting(2).await;

    first.release(Release::ConnectionFailed);
    gateway.until_waiting(3).await;
    // The node gets no calls right after a failure.
    settle().await;
    assert_eq!(gateway.scheduler.snapshot().await.active, []);
    clock.advance(seconds(3));
    go(&mut first).await;
    // Its second chance was the last.
    first.release(Release::ConnectionFailed);
    let failed = state(&mut first, |state| matches!(state, WaitState::Failed(_))).await;
    assert_eq!(failed, WaitState::Failed(WaitFailure::NodeLost));

    clock.advance(seconds(3));
    go(&mut second).await;
    second.finish(Outcome::Ok, Usage::default());
    go(&mut third).await;
}

/// The node gets no calls right after a failure, whichever it was. What the
/// agent says meanwhile does not count: the end of that very call makes it
/// speak, and it may not know yet that the engine is dead. A machine that has
/// started again is another matter.
#[tokio::test]
async fn only_time_or_a_new_boot_ends_the_pause_after_a_failure() {
    for why in [Release::ConnectionFailed, Release::NoAnswer] {
        let (gateway, clock) = start(one_node()).await;
        let mut agent = gateway.online("node-a", "boot-1").await;
        let class = TrafficClass::Interactive;
        let mut first = gateway.submit("alice", class, "model-a").await;
        go(&mut first).await;
        first.release(why);
        gateway.until_waiting(1).await;
        agent.inference(true, &["gufo/model-a"]).await;
        settle().await;
        assert_eq!(gateway.scheduler.snapshot().await.active, [], "{why:?}");
        // The agent connects again, and the machine is the same.
        let mut agent = gateway.agent("node-a", "boot-1").await;
        agent.inference(true, &[]).await;
        settle().await;
        assert_eq!(gateway.scheduler.snapshot().await.active, [], "{why:?}");
        clock.advance(seconds(3));
        go(&mut first).await;
        first.finish(Outcome::Ok, Usage::default());

        let mut second = gateway.submit("alice", class, "model-a").await;
        go(&mut second).await;
        second.release(why);
        gateway.until_waiting(1).await;
        settle().await;
        assert_eq!(gateway.scheduler.snapshot().await.active, [], "{why:?}");
        let _agent = gateway.online("node-a", "boot-2").await;
        go(&mut second).await;
    }
}

/// An answer that breaks off is not given again, but the engine is as dead as
/// if it had not begun: whoever waits is not sent to it at once.
#[tokio::test]
async fn an_answer_that_breaks_off_puts_the_node_aside() {
    for (outcome, pause) in [
        (Outcome::AnswerCut, true),
        (Outcome::NodeLost, true),
        (Outcome::Ok, false),
        (Outcome::ClientGone, false),
        (Outcome::UpstreamError(500), false),
    ] {
        let (gateway, clock) = start(one_node()).await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let class = TrafficClass::Interactive;
        let mut first = gateway.submit("alice", class, "model-a").await;
        go(&mut first).await;
        assert!(first.deliver().await);
        let mut second = gateway.submit("alice", class, "model-a").await;
        gateway.until_waiting(1).await;
        first.finish(outcome, Usage::default());
        if pause {
            settle().await;
            assert_eq!(gateway.scheduler.snapshot().await.active, [], "{outcome:?}");
            clock.advance(seconds(3));
        }
        go(&mut second).await;
        second.finish(Outcome::Ok, Usage::default());
        let outcomes: Vec<Outcome> = gateway.records().await.iter().map(|c| c.outcome).collect();
        assert_eq!(outcomes, [outcome, Outcome::Ok]);
    }
}

#[tokio::test]
async fn dropped_ticket_frees_the_node_and_stopped_scheduler_is_noticed() {
    let (gateway, _) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let class = TrafficClass::Interactive;
    let mut running = gateway.submit("alice", class, "model-a").await;
    go(&mut running).await;
    let mut waiting = gateway.submit("alice", class, "model-b").await;
    gateway.until_waiting(1).await;
    drop(running);
    go(&mut waiting).await;
    // Only the first word on how it ended counts.
    waiting.finish(Outcome::UpstreamError(500), Usage::default());
    waiting.finish(Outcome::Ok, Usage::default());
    drop(waiting);
    let outcomes: Vec<Outcome> = gateway.records().await.iter().map(|c| c.outcome).collect();
    assert_eq!(outcomes, [Outcome::ClientGone, Outcome::UpstreamError(500)]);

    let mut left = gateway.submit("alice", class, "model-a").await;
    go(&mut left).await;
    drop(gateway);
    assert_eq!(within(left.next()).await, None);
    assert!(!within(left.deliver()).await);
}

#[tokio::test]
async fn full_queue_counts_only_calls_of_the_class_that_wait() {
    let mut config = one_node();
    config["policy"] = json!({"interactive": {"max_queue": 1}});
    let (gateway, _) = start(config).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut running = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    go(&mut running).await;
    let _other = gateway
        .submit("agent", TrafficClass::Agent, "model-b")
        .await;
    let _waiting = gateway
        .submit("alice", TrafficClass::Interactive, "model-b")
        .await;
    let refused = gateway
        .scheduler
        .submit(request("alice", TrafficClass::Interactive, "model-b"))
        .await;
    assert!(
        matches!(refused, Err(SubmitError::QueueFull { retry_after_s }) if retry_after_s > 0),
        "{refused:?}"
    );
}

/// The operator wakes a node that is shutting down. Its agent reconnects and
/// repeats that it is, which undoes the wake: it is asked again when the node
/// is off.
#[tokio::test]
async fn operator_wake_survives_a_shutdown_in_progress() {
    let mut config = one_node();
    config["policy"] = json!({"wake_timeout_s": 60});
    let (gateway, clock) = start(config).await;
    let node = node_id("node-a");
    let wake = || gateway.scheduler.wake(&node, "test");

    let mut agent = gateway.online("node-a", "boot-1").await;
    // Up already: nothing to do.
    wake().await.unwrap();
    assert_eq!(gateway.wake.count(), 0);

    for in_time in [true, false] {
        agent.shutting_down().await;
        gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
        let packets = gateway.wake.count();
        wake().await.unwrap();
        gateway.until_phase("node-a", NodePhase::Waking).await;
        drop(agent);
        let mut again = gateway.agent("node-a", "boot-1").await;
        again.shutting_down().await;
        gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
        assert_eq!(gateway.wake.count(), packets + 1);
        if !in_time {
            clock.advance(seconds(61));
            settle().await;
        }
        drop(again);
        if in_time {
            gateway.until_phase("node-a", NodePhase::Waking).await;
            assert_eq!(gateway.wake.count(), packets + 2);
            // Once it has started, the wish is fulfilled.
            agent = gateway.online("node-a", "boot-2").await;
            agent.shutting_down().await;
            gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
            drop(agent);
            gateway.until_phase("node-a", NodePhase::Off).await;
            settle().await;
            assert_eq!(gateway.node("node-a").await.phase, NodePhase::Off);
            agent = gateway.online("node-a", "boot-1").await;
        } else {
            // Too late: nobody remembers.
            gateway.until_phase("node-a", NodePhase::Off).await;
            settle().await;
            assert_eq!(gateway.node("node-a").await.phase, NodePhase::Off);
            break;
        }
    }
}

#[tokio::test]
async fn sessions_run_from_online_to_off() {
    let mut config = one_node();
    config["policy"] = json!({"unreachable_grace_s": 60});
    let (gateway, clock) = start(config).await;
    let at = |s: i64| UnixMs(START.0 + s * 1000);

    // Woken by a call; shuts down by itself, reconnecting in between.
    let ticket = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    gateway.until_phase("node-a", NodePhase::Waking).await;
    clock.advance(seconds(40));
    let agent = gateway.online("node-a", "boot-1").await;
    drop(ticket);
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    clock.advance(seconds(60));
    agent.shutting_down().await;
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Off).await;

    // Switched on by hand; restarts without a word, 20 s in all.
    clock.advance(seconds(100));
    let agent = gateway.online("node-a", "boot-2").await;
    clock.advance(seconds(100));
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    clock.advance(seconds(20));
    let agent = gateway.online("node-a", "boot-3").await;

    // Loses power.
    clock.advance(seconds(80));
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    clock.advance(seconds(60));
    gateway.until_phase("node-a", NodePhase::Off).await;

    eventually("all sessions are closed", || async {
        let sessions = sessions(&gateway).await;
        sessions.len() == 3 && sessions.iter().all(|session| session.ended_at.is_some())
    })
    .await;
    let sessions = sessions(&gateway).await;
    let found: Vec<_> = sessions
        .iter()
        .map(|s| (s.started_at, s.ended_at.unwrap(), s.end_reason.as_deref()))
        .collect();
    assert_eq!(
        found,
        [
            (at(40), at(100), Some("idle")),
            (at(200), at(300), Some("rebooted")),
            (at(320), at(460), Some("connection_lost")),
        ]
    );
    assert_ne!(sessions[0].wake_reason, "not_requested");
    assert_eq!(sessions[1].wake_reason, "not_requested");
    let phases = query(
        &gateway,
        "SELECT from_phase || '>' || to_phase FROM node_events ORDER BY id LIMIT 4",
    );
    assert_eq!(
        phases,
        [
            "off>waking",
            "waking>online",
            "online>unreachable",
            "unreachable>online"
        ]
    );
}

/// A session that was open when the gateway stopped goes on if the node is
/// still there, and is closed if nobody hears of it.
#[tokio::test]
async fn sessions_outlive_the_gateway() {
    let nodes = config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]);
    let (gateway, clock) = start(nodes.clone()).await;
    let _a = gateway.online("node-a", "boot-1").await;
    let _b = gateway.online("node-b", "boot-1").await;
    eventually("both are open", || async {
        sessions(&gateway).await.len() == 2
    })
    .await;

    clock.advance(seconds(10));
    let gateway = gateway.restart(setup(nodes, &clock)).await;
    let _a = gateway.online("node-a", "boot-1").await;
    clock.advance(seconds(121));
    eventually("one is closed", || async {
        let sessions = sessions(&gateway).await;
        sessions.iter().any(|session| session.ended_at.is_some())
    })
    .await;
    settle().await;
    let sessions = sessions(&gateway).await;
    assert_eq!(sessions.len(), 2);
    for session in sessions {
        let reason = session.end_reason.as_deref();
        if session.node == node_id("node-a") {
            assert_eq!((session.ended_at, reason), (None, None));
        } else {
            assert_eq!(reason, Some("gateway_restarted"));
        }
    }
}

/// A wake-up takes longer than a call for a person waits before a second node is
/// switched on. The node that arrives says a moment later that it is ready:
/// between the two it must not look like one that is up and of no use.
#[tokio::test]
async fn a_node_that_has_just_come_up_is_not_a_reason_to_wake_another() {
    let nodes = config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]);
    let (gateway, clock) = start(nodes).await;
    let mut call = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    gateway.until_phase("node-a", NodePhase::Waking).await;
    clock.advance(seconds(45));
    settle().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    assert_eq!(go(&mut call).await, node_id("node-a"));
    assert_eq!(gateway.node("node-b").await.phase, NodePhase::Off);
}

/// The agent of a node that is on starts again: a call that comes meanwhile
/// waits for it, and no other node is woken.
#[tokio::test]
async fn a_node_whose_agent_starts_again_is_waited_for() {
    let nodes = config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]);
    let (gateway, clock) = start(nodes).await;
    for comes_back in [true, false] {
        let agent = gateway.online("node-b", "boot-1").await;
        clock.advance(seconds(100));
        drop(agent);
        gateway.until_phase("node-b", NodePhase::Unreachable).await;
        let mut call = gateway
            .submit("alice", TrafficClass::Interactive, "model-a")
            .await;
        clock.advance(seconds(19));
        settle().await;
        assert_eq!(gateway.wake.count(), 0);
        if comes_back {
            let _agent = gateway.online("node-b", "boot-1").await;
            assert_eq!(go(&mut call).await, node_id("node-b"));
            assert_eq!(gateway.wake.count(), 0);
        } else {
            clock.advance(seconds(1));
            gateway.until_wol(1).await;
        }
    }
}

/// What makes a node late is how long it has been on its way, not how long the
/// call has waited: one that comes when the node is late already does not wait
/// for as long again before another is woken.
#[tokio::test]
async fn a_late_node_has_a_backup_also_for_a_call_that_has_just_come() {
    let nodes = config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]);
    let (gateway, clock) = start(nodes).await;
    let first = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    gateway.until_phase("node-a", NodePhase::Waking).await;
    clock.advance(seconds(65));
    drop(first);
    let _second = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    clock.advance(seconds(24));
    settle().await;
    assert_eq!(gateway.node("node-b").await.phase, NodePhase::Off);
    clock.advance(seconds(1));
    gateway.until_phase("node-b", NodePhase::Waking).await;
}

/// The gateway is started again while a node is on: its agent will be back in a
/// moment. A call that comes before that waits for it. Waking a node, which
/// could well be another one, would start a machine for nothing.
#[tokio::test]
async fn a_node_that_was_on_before_a_restart_is_waited_for() {
    let nodes = config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]);
    for comes_back in [true, false] {
        let (gateway, clock) = start(nodes.clone()).await;
        let agent = gateway.online("node-b", "boot-1").await;
        eventually("its session is open", || async {
            sessions(&gateway).await.len() == 1
        })
        .await;
        drop(agent);
        let gateway = gateway.restart(setup(nodes.clone(), &clock)).await;
        let mut call = gateway
            .submit("alice", TrafficClass::Interactive, "model-a")
            .await;
        clock.advance(seconds(34));
        settle().await;
        assert_eq!(gateway.wake.count(), 0);
        if comes_back {
            let _agent = gateway.online("node-b", "boot-1").await;
            assert_eq!(go(&mut call).await, node_id("node-b"));
            assert_eq!(gateway.wake.count(), 0);
        } else {
            // It went off while nobody was looking.
            clock.advance(seconds(1));
            gateway.until_wol(1).await;
        }
    }
}

fn command(id: &str, action: Action) -> SignedCommand {
    let command = Command {
        command_id: id.to_owned(),
        node_id: node_id("node-a"),
        issued_at: START,
        expires_at: UnixMs(START.0 + 60_000),
        action,
    };
    envelope(serde_json::to_vec(&command).unwrap())
}

/// Not really signed: checking is up to the agent.
fn envelope(payload: Vec<u8>) -> SignedCommand {
    use base64::Engine as _;
    SignedCommand {
        payload: base64::engine::general_purpose::STANDARD.encode(payload),
        key_id: "test".to_owned(),
        signature: "none".to_owned(),
    }
}

#[tokio::test]
async fn control_messages_reach_the_agent() {
    let (gateway, clock) = start(one_node()).await;
    let node = node_id("node-a");
    let scheduler = &gateway.scheduler;
    let collect = command("cmd-1", Action::CollectDiagnostics);
    let unknown = node_id("node-z");
    for (node, error) in [
        (&unknown, ControlError::UnknownNode),
        (&node, ControlError::NotConnected),
    ] {
        let result = scheduler.deliver(node, collect.clone()).await;
        assert_eq!(result, Err(error));
        let result = scheduler.keep_awake(node, "test", clock.now()).await;
        assert_eq!(result, Err(error));
    }
    assert_eq!(
        scheduler.wake(&unknown, "test").await,
        Err(ControlError::UnknownNode)
    );

    let mut agent = gateway.online("node-a", "boot-1").await;
    let until = UnixMs(START.0 + 60_000);
    let asked = scheduler.keep_awake(&node, "test", until).await;
    assert_eq!(asked, Ok(NodePhase::Online));
    assert_eq!(asked_to_stay_on(&mut agent).await, ("test".into(), until));
    // One that this build cannot read is forwarded all the same.
    for sent in [collect, envelope(b"from the future".to_vec())] {
        scheduler.deliver(&node, sent.clone()).await.unwrap();
        match agent.next().await {
            FromGateway::Message(GatewayMessage::Command(received)) => assert_eq!(received, sent),
            other => panic!("{other:?}"),
        }
    }
    let status = || {
        query(
            &gateway,
            "SELECT command_id || ' ' || action || ' ' || status || ' ' || coalesce(message, '-') \
             FROM commands",
        )
    };
    eventually("the command is recorded", || async {
        status() == ["cmd-1 collect_diagnostics delivered -"]
    })
    .await;
    // Reports on commands that were never sent leave no trace.
    for id in ["cmd-1", "cmd-9"] {
        agent
            .send(json!({
                "type": "command_update",
                "command_id": id,
                "status": {"type": "failed"},
                "message": "no space",
            }))
            .await;
    }
    eventually("the outcome is recorded", || async {
        status() == ["cmd-1 collect_diagnostics failed no space"]
    })
    .await;
}

/// The next message, which must be a keep-awake: its reason and its end.
async fn asked_to_stay_on(agent: &mut Agent) -> (String, UnixMs) {
    match agent.next().await {
        FromGateway::Message(GatewayMessage::KeepAwake { reason, until }) => (reason, until),
        other => panic!("{other:?}"),
    }
}

/// The gateway knows that the agent has read all that was sent to it, and had
/// nothing more to say: what the agent reports now comes after its
/// confirmation, on the same connection.
async fn known_to_have_read(gateway: &Gateway, agent: &mut Agent) {
    told_nothing(gateway, agent).await;
    agent.inference(true, &["model-b"]).await;
    gateway.until_loaded("node-a").await;
}

/// Nothing has been sent to the agent before this.
async fn told_nothing(gateway: &Gateway, agent: &mut Agent) {
    let marker = command("marker", Action::CollectDiagnostics);
    let node = node_id("node-a");
    gateway.scheduler.deliver(&node, marker).await.unwrap();
    let next = agent.next().await;
    assert!(
        matches!(next, FromGateway::Message(GatewayMessage::Command(_))),
        "{next:?}"
    );
}

/// What the operator has asked for outlives the agent it was said to, and ends
/// when it was to end however often it is said again.
#[tokio::test]
async fn an_agent_that_connects_again_hears_what_the_operator_has_asked() {
    let (gateway, clock) = start(one_node()).await;
    let node = node_id("node-a");
    let scheduler = &gateway.scheduler;
    let hours = |hours: i64| UnixMs(START.0 + hours * 3_600_000);
    let mut agent = gateway.online("node-a", "boot-0").await;
    let day = hours(24);
    scheduler.keep_awake(&node, "long job", day).await.unwrap();
    asked_to_stay_on(&mut agent).await;
    for boot in ["boot-0", "boot-1", "boot-2"] {
        drop(agent);
        clock.advance(seconds(3600));
        agent = gateway.online("node-a", boot).await;
        let told = asked_to_stay_on(&mut agent).await;
        assert_eq!(told, ("long job".into(), day), "{boot}");
    }

    // Shorter, and that alone is repeated.
    let sooner = hours(5);
    scheduler.keep_awake(&node, "short", sooner).await.unwrap();
    asked_to_stay_on(&mut agent).await;
    drop(agent);
    let mut agent = gateway.online("node-a", "boot-3").await;
    assert_eq!(asked_to_stay_on(&mut agent).await, ("short".into(), sooner));
    told_nothing(&gateway, &mut agent).await;

    // It is over when the clock of the gateway says so: that of the node may
    // be behind.
    clock.set(sooner);
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));
    known_to_have_read(&gateway, &mut agent).await;
    drop(agent);
    let mut agent = gateway.online("node-a", "boot-4").await;
    told_nothing(&gateway, &mut agent).await;

    // Over while the agent was away: it hears of it once.
    scheduler
        .keep_awake(&node, "short", hours(6))
        .await
        .unwrap();
    drop(agent);
    clock.set(hours(7));
    settle().await;
    let mut agent = gateway.online("node-a", "boot-4").await;
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));
    told_nothing(&gateway, &mut agent).await;
}

#[tokio::test]
async fn a_keep_awake_is_taken_back() {
    let (gateway, clock) = start(one_node()).await;
    let node = node_id("node-a");
    let scheduler = &gateway.scheduler;
    let until = UnixMs(START.0 + 3_600_000);
    let refused = scheduler.cancel_keep_awake(&node_id("node-z")).await;
    assert_eq!(refused, Err(ControlError::UnknownNode));
    // There is nothing to take back, and nobody to tell.
    let refused = scheduler.cancel_keep_awake(&node).await;
    assert_eq!(refused, Err(ControlError::NotConnected));

    // This gateway knows of none, but the agent may have one of before.
    let mut agent = gateway.online("node-a", "boot-1").await;
    let taken = scheduler.cancel_keep_awake(&node).await;
    assert_eq!(taken, Ok(NodePhase::Online));
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));

    scheduler.keep_awake(&node, "a job", until).await.unwrap();
    scheduler.cancel_keep_awake(&node).await.unwrap();
    assert_eq!(asked_to_stay_on(&mut agent).await.1, until);
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));
    known_to_have_read(&gateway, &mut agent).await;
    drop(agent);
    let mut agent = gateway.online("node-a", "boot-1").await;
    told_nothing(&gateway, &mut agent).await;

    // The agent is away, and may still have it when it comes back. The clock
    // is set back meanwhile: what was taken back stays so.
    scheduler.keep_awake(&node, "a job", until).await.unwrap();
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    let taken = scheduler.cancel_keep_awake(&node).await;
    assert_eq!(taken, Ok(NodePhase::Unreachable));
    clock.set(UnixMs(START.0 - 3_600_000));
    let mut agent = gateway.online("node-a", "boot-1").await;
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));
    told_nothing(&gateway, &mut agent).await;
}

/// The connection is dead when a request ends, and nobody has noticed: writing
/// to it goes well, and the agent, which is on its way back, knows nothing.
#[tokio::test]
async fn the_end_of_a_keep_awake_is_repeated_until_an_agent_has_read_it() {
    let node = node_id("node-a");
    for cancelled in [true, false] {
        let (gateway, clock) = start(one_node()).await;
        let scheduler = &gateway.scheduler;
        let until = UnixMs(START.0 + 3_600_000);
        let mut agent = gateway.online("node-a", "boot-1").await;
        scheduler.keep_awake(&node, "a job", until).await.unwrap();
        assert_eq!(asked_to_stay_on(&mut agent).await.1, until);
        agent.vanish().await;
        if cancelled {
            let taken = scheduler.cancel_keep_awake(&node).await;
            assert_eq!(taken, Ok(NodePhase::Online));
        } else {
            clock.set(until);
        }
        settle().await;

        // The next connection is no better, and this time it is noticed.
        let dead = gateway.connect("node-a", "boot-1").await;
        settle().await;
        drop(dead);
        settle().await;
        // It is over, also if the clock is set back meanwhile.
        clock.set(START);
        settle().await;

        let mut agent = gateway.online("node-a", "boot-1").await;
        let (_, end) = asked_to_stay_on(&mut agent).await;
        assert_eq!(end, UnixMs(0), "cancelled: {cancelled}");
        known_to_have_read(&gateway, &mut agent).await;
        let mut agent = gateway.online("node-a", "boot-1").await;
        told_nothing(&gateway, &mut agent).await;
    }
}

/// The gateway has started again and knows of no request, but the agent has one,
/// and a dead connection.
#[tokio::test]
async fn a_keep_awake_of_before_is_taken_back_over_a_dead_connection() {
    let (gateway, _) = start(one_node()).await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    agent.vanish().await;
    let taken = gateway
        .scheduler
        .cancel_keep_awake(&node_id("node-a"))
        .await;
    assert_eq!(taken, Ok(NodePhase::Online));
    let mut agent = gateway.online("node-a", "boot-1").await;
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));
}

/// Between two ticks nobody looks whether it has been read.
#[tokio::test]
async fn an_agent_that_is_soon_back_does_not_hear_the_end_twice() {
    let clock = Arc::new(ManualClock::new(START));
    let mut setup = setup(one_node(), &clock);
    setup.scheduler.tick = seconds(3600);
    let gateway = setup.start().await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    let taken = gateway
        .scheduler
        .cancel_keep_awake(&node_id("node-a"))
        .await;
    assert_eq!(taken, Ok(NodePhase::Online));
    assert_eq!(asked_to_stay_on(&mut agent).await.1, UnixMs(0));
    known_to_have_read(&gateway, &mut agent).await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    told_nothing(&gateway, &mut agent).await;
}

/// It may be too late to stop it: then the request is good for the next time.
#[tokio::test]
async fn a_keep_awake_for_a_node_that_is_going_off_holds_when_it_is_back() {
    let (gateway, _) = start(one_node()).await;
    let node = node_id("node-a");
    let until = UnixMs(START.0 + 3_600_000);
    let mut agent = gateway.online("node-a", "boot-1").await;
    agent.shutting_down().await;
    gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
    let asked = gateway.scheduler.keep_awake(&node, "a job", until).await;
    assert_eq!(asked, Ok(NodePhase::ShuttingDown));
    assert_eq!(asked_to_stay_on(&mut agent).await.1, until);
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Off).await;
    // Nobody hears a new one.
    let refused = gateway.scheduler.keep_awake(&node, "late", until).await;
    assert_eq!(refused, Err(ControlError::NotConnected));
    let mut agent = gateway.online("node-a", "boot-2").await;
    assert_eq!(asked_to_stay_on(&mut agent).await, ("a job".into(), until));

    // It goes with the node, if that leaves the configuration.
    let elsewhere = config(&[("node-b", NOWHERE.to_owned())]);
    gateway.replace_config(elsewhere).await;
    gateway.replace_config(one_node()).await;
    let mut agent = gateway.online("node-a", "boot-2").await;
    told_nothing(&gateway, &mut agent).await;
}

#[tokio::test]
async fn config_is_published_and_nodes_come_and_go() {
    let (gateway, clock) = start(one_node()).await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    let class = TrafficClass::Interactive;
    let mut running = gateway.submit("alice", class, "model-a").await;
    go(&mut running).await;
    assert!(running.deliver().await);
    let mut waiting = gateway.submit("alice", class, "model-b").await;
    gateway.until_waiting(1).await;

    // The only node is replaced by another.
    let published = gateway.scheduler.config();
    gateway
        .replace_config(config(&[("node-b", NOWHERE.to_owned())]))
        .await;
    assert_eq!(published.borrow().nodes[0].id, node_id("node-b"));
    assert!(matches!(agent.next().await, FromGateway::Closed(_)));
    state(&mut waiting, |state| *state == WaitState::Waking).await;
    let snapshot = gateway.scheduler.snapshot().await;
    assert_eq!(snapshot.nodes.len(), 1);
    assert_eq!(snapshot.active.len(), 1);
    // The agent of the old one is not wanted any more.
    let mut unwanted = gateway.agent("node-a", "boot-1").await;
    assert!(matches!(unwanted.next().await, FromGateway::Closed(_)));

    let _other = gateway.online("node-b", "boot-1").await;
    assert_eq!(go(&mut waiting).await, node_id("node-b"));

    // What runs on the old one goes on for as long as it takes.
    clock.advance(seconds(3600));
    settle().await;
    assert_eq!(gateway.scheduler.snapshot().await.active.len(), 2);
    running.finish(Outcome::Ok, Usage::default());
    gateway.until_active(1).await;
    let records = gateway.store.recent_calls(2).await.unwrap();
    assert_eq!(records[1].outcome, Outcome::Ok);
    let sessions = sessions(&gateway).await;
    assert_eq!(sessions[0].end_reason.as_deref(), Some("node_removed"));
}

/// Whoever changes the configuration must know if nobody has taken it.
#[test]
fn config_cannot_be_replaced_when_the_scheduler_has_stopped() {
    let runtime = || {
        tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
    };
    let config: GatewayConfig = serde_json::from_value(one_node()).unwrap();
    let first = runtime();
    let gateway = first.block_on(Setup::new(one_node()).start());
    let scheduler = gateway.scheduler.clone();
    let replaced = first.block_on(scheduler.replace_config(config.clone()));
    assert!(replaced.is_ok());
    // The task goes with its runtime.
    drop(first);
    let replaced = runtime().block_on(scheduler.replace_config(config));
    assert!(
        matches!(replaced, Err(ReplaceConfigError::Stopped)),
        "{replaced:?}"
    );
}

/// Stopping, step by step: who waits is told at once, who is being served goes
/// on, and in the end nothing is left without an outcome.
#[tokio::test]
async fn stopping_turns_away_those_who_wait_and_lets_the_others_finish() {
    let (gateway, _) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let class = TrafficClass::Interactive;
    let mut served = gateway.submit("alice", class, "model-a").await;
    go(&mut served).await;
    assert!(served.deliver().await);
    let mut waiting = gateway.submit("alice", class, "model-a").await;
    gateway.until_waiting(1).await;

    gateway.scheduler.turn_away().await;
    let state = state(&mut waiting, |state| matches!(state, WaitState::Failed(_))).await;
    assert_eq!(state, WaitState::Failed(WaitFailure::Stopping));
    let refused = gateway
        .scheduler
        .submit(request("alice", class, "model-a"))
        .await;
    assert_eq!(refused.unwrap_err(), SubmitError::Stopped);
    // The agents and the operator are still listened to.
    assert_eq!(gateway.node("node-a").await.phase, NodePhase::Online);
    assert_eq!(gateway.scheduler.snapshot().await.active.len(), 1);
    served.finish(Outcome::Ok, Usage::default());
    gateway.until_active(0).await;

    let outcomes: Vec<Outcome> = (gateway.records().await.iter())
        .map(|record| record.outcome)
        .collect();
    assert_eq!(outcomes, [Outcome::Ok, Outcome::GatewayRestarted]);
}

/// A call that comes back to the queue has nobody to wait for, and a node that
/// is off is not woken any more.
#[tokio::test]
async fn a_stopping_gateway_starts_nothing() {
    let (gateway, clock) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let class = TrafficClass::Interactive;
    let mut taken_back = gateway.submit("alice", class, "model-a").await;
    go(&mut taken_back).await;
    gateway.scheduler.turn_away().await;
    taken_back.release(Release::ConnectionFailed);
    let after = state(&mut taken_back, |state| {
        matches!(state, WaitState::Failed(_))
    })
    .await;
    assert_eq!(after, WaitState::Failed(WaitFailure::Stopping));
    clock.advance(seconds(60));
    settle().await;
    assert_eq!(gateway.wake.count(), 0);
}

#[tokio::test]
async fn what_is_still_running_can_be_abandoned_and_then_the_scheduler_ends() {
    let (gateway, _) = start(one_node()).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut ticket = gateway
        .submit("alice", TrafficClass::Interactive, "model-a")
        .await;
    go(&mut ticket).await;
    assert!(ticket.deliver().await);
    gateway.scheduler.turn_away().await;
    gateway.scheduler.abandon().await;
    let state = state(&mut ticket, |state| matches!(state, WaitState::Failed(_))).await;
    assert_eq!(state, WaitState::Failed(WaitFailure::Stopping));
    // The proxy says how it ended for the client: the row stays as it is.
    ticket.finish(Outcome::ClientGone, Usage::default());
    assert_eq!(gateway.record().await.outcome, Outcome::GatewayRestarted);

    let stopped = tokio::spawn({
        let scheduler = gateway.scheduler.clone();
        async move { scheduler.stopped().await }
    });
    settle().await;
    assert!(!stopped.is_finished());
    gateway.scheduler.finish().await;
    within(stopped).await.unwrap();
    assert!(gateway.scheduler.try_snapshot().await.is_none());
}
