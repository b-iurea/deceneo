#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The whole agent when something around it goes wrong: a llama-swap that
//! answers in part, a power-off interrupted by the shutdown itself, a clock
//! that is wrong, values that make no sense.

mod support;

use std::fs;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use deceneo_agent::clock::Clocks;
use deceneo_agent::settings::Settings;
use deceneo_proto::{
    Action, AgentMessage, Clock, Command, CommandStatus, GatewayMessage, ManualClock, Service,
    SystemClock, UnixMs, Welcome, sign,
};
use futures_util::future::join_all;
use support::*;

struct Bench {
    // Holds the files of the node.
    _node: FakeNode,
    llama_swap: ScriptedLlamaSwap,
    gateway: FakeGateway,
    settings: Settings,
}

impl Bench {
    async fn new(script: Script) -> Self {
        let node = FakeNode::new();
        let llama_swap = ScriptedLlamaSwap::start(script).await;
        let gateway = FakeGateway::start().await;
        let mut settings = settings(&node, &llama_swap.url);
        settings.gateway_url = gateway.url();
        Self {
            _node: node,
            llama_swap,
            gateway,
            settings,
        }
    }
}

/// Clocks that the test moves by hand. The monotonic one begins at 0.
fn manual(wall: UnixMs) -> (Clocks, Arc<ManualClock>, Arc<ManualClock>) {
    let wall = Arc::new(ManualClock::new(wall));
    let monotonic = Arc::new(ManualClock::new(UnixMs(0)));
    let clocks = Clocks {
        wall: wall.clone(),
        monotonic: monotonic.clone(),
    };
    (clocks, wall, monotonic)
}

// llama-swap that answers in part.

#[tokio::test]
async fn a_node_whose_models_cannot_be_read_still_goes_off_when_idle() {
    for running in [
        Reply::Http(200, r#"{"running":null}"#),
        Reply::Http(500, ""),
        Reply::HangUp,
    ] {
        let script = Script {
            running,
            ..Script::default()
        };
        let mut bench = Bench::new(script).await;
        bench.settings.timings.idle_timeout_ms = 200;
        bench.settings.timings.orphan_timeout_ms = 1000;
        bench.settings.timings.llama_swap_restart_ms = 20;
        let agent = Agent::start(&bench.settings);
        let mut link = bench.gateway.agent().await;
        eventually("the power-off", || agent.power.power_offs() == 1).await;
        let reason = link.shutting_down().await;
        assert!(reason.starts_with("no requests for"), "{reason}");
        assert_eq!(agent.power.restarts(), 0, "it was working: {running:?}");
        agent.stop().await;
    }
}

#[tokio::test]
async fn a_count_without_models_still_protects_the_requests() {
    let script = Script {
        in_flight: vec!["7"],
        running: Reply::Http(200, "<html>"),
        ..Script::default()
    };
    let mut bench = Bench::new(script).await;
    bench.settings.timings.idle_timeout_ms = 50;
    // It counts until the first snapshot, which can take its time.
    bench.settings.timings.orphan_timeout_ms = 500;
    bench.settings.timings.llama_swap_restart_ms = 20;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    let state = link.state("the count", |state| state.in_flight == 1).await;
    assert!(!state.ready, "nobody knows what it can serve");
    link.quiet_for(Duration::from_millis(700)).await;
    assert_eq!(agent.power.restarts(), 0, "a restart cuts the request");
    assert_eq!(agent.power.power_offs(), 0);

    // Read again without being told.
    let good = Script::default().running;
    bench.llama_swap.change(|script| script.running = good);
    link.ready().await;
    agent.stop().await;
}

#[tokio::test]
async fn without_a_count_the_node_goes_off_and_only_a_silent_llama_swap_is_restarted() {
    // All at the same time: each takes as long as the orphan timeout.
    let cases = [
        (Reply::HangUp, 1),
        // The connection is taken, and nothing else happens.
        (Reply::Silence, 1),
        (Reply::Http(401, ""), 0),
        (Reply::Http(502, ""), 0),
        // An answer, but not one with a snapshot.
        (
            Reply::Http(200, "data:{\"type\":\"inflight\",\"data\":\"?\"}\n\n"),
            0,
        ),
        (Reply::Http(200, ""), 0),
        // The same on a stream that stays open, as after an update of
        // llama-swap that changes the format: no event at all, another one
        // only, a type with a new name, a request before the snapshot.
        (Reply::Unfinished(""), 0),
        (
            Reply::Unfinished("data:{\"type\":\"modelStatus\",\"data\":\"[]\"}\n\n"),
            0,
        ),
        (
            Reply::Unfinished(
                r#"data:{"type":"requests","data":"{\"operation\":\"snapshot\"}"}

"#,
            ),
            0,
        ),
        (
            Reply::Unfinished(
                r#"data:{"type":"inflight","data":"{\"operation\":\"upsert\",\"request\":{\"id\":\"7\"}}"}

"#,
            ),
            0,
        ),
    ];
    let seen = join_all(cases.map(|(events, _)| async move {
        let script = Script {
            events: Some(events),
            ..Script::default()
        };
        let mut bench = Bench::new(script).await;
        // Several attempts fit in the time that leads to a restart, as in the
        // defaults: headers that are late once on a busy machine are not it.
        bench.settings.timings.request_timeout_ms = 150;
        bench.settings.timings.llama_swap_restart_ms = 400;
        bench.settings.timings.orphan_timeout_ms = 1200;
        let agent = Agent::start(&bench.settings);
        let mut link = bench.gateway.agent().await;
        // The requests are unknown either way, and the rest of llama-swap works:
        // it is paused, and the node goes off at the first attempt.
        let end = Instant::now() + Duration::from_millis(1800);
        while agent.power.power_offs() == 0 && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let (restarts, power_offs) = (agent.power.restarts(), agent.power.power_offs());
        agent.stop().await;
        let (mut announced, mut cancelled) = (0, 0);
        while let Some(message) = link.next_or_end().await {
            match message {
                AgentMessage::ShuttingDown { .. } => announced += 1,
                AgentMessage::ShutdownCancelled => cancelled += 1,
                _ => {}
            }
        }
        [restarts, power_offs, announced, cancelled]
    }))
    .await;
    let wrong: Vec<_> = cases
        .iter()
        .zip(seen)
        .filter(|((_, restarts), seen)| *seen != [*restarts, 1, 1, 0])
        .map(
            |((events, _), [restarts, power_offs, announced, cancelled])| {
                format!(
                    "{restarts} restarts, {power_offs} power-offs, {announced} announcements, \
                 {cancelled} cancellations with {events:?}"
                )
            },
        )
        .collect();
    assert!(wrong.is_empty(), "{wrong:#?}");
}

#[tokio::test]
async fn a_llama_swap_that_comes_back_during_the_pause_cancels() {
    let script = Script {
        events: Some(Reply::Http(502, "")),
        pause: Reply::Silence,
        ..Script::default()
    };
    let mut bench = Bench::new(script).await;
    bench.settings.timings.orphan_timeout_ms = 100;
    bench.settings.timings.pause_timeout_ms = 500;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    eventually("the pause", || {
        bench.llama_swap.asked("/api/models/pause") == 1
    })
    .await;
    bench.llama_swap.change(|script| script.events = None);
    // Resumed first.
    assert!(link.cancelled().await.ready);
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn a_llama_swap_that_refuses_the_pause_does_not_keep_the_node_on() {
    let script = Script {
        pause: Reply::Http(404, ""),
        ..Script::default()
    };
    let mut bench = Bench::new(script).await;
    bench.settings.timings.idle_timeout_ms = 100;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    assert_eq!(bench.llama_swap.asked("/api/models/pause"), 1);
    // It is not taken back, and not done twice.
    let stays = async {
        loop {
            match link.next().await {
                AgentMessage::Inference(state) => assert!(!state.ready),
                other => panic!("{other:?}"),
            }
        }
    };
    let time = Duration::from_millis(300);
    assert!(tokio::time::timeout(time, stays).await.is_err());
    assert_eq!(agent.power.power_offs(), 1);
    agent.stop().await;
}

#[tokio::test]
async fn a_pause_without_an_answer_still_cancels() {
    for pause in [Reply::HangUp, Reply::Silence] {
        let script = Script {
            pause,
            ..Script::default()
        };
        let mut bench = Bench::new(script).await;
        bench.settings.timings.idle_timeout_ms = 100;
        bench.settings.timings.pause_timeout_ms = 30;
        let agent = Agent::start(&bench.settings);
        let mut link = bench.gateway.agent().await;
        link.shutting_down().await;
        assert!(link.cancelled().await.ready, "resumed first");
        assert_eq!(agent.power.power_offs(), 0);
        agent.stop().await;
    }
}

/// llama-swap says every time that nothing is in flight, and then something
/// goes wrong with it, always the same.
#[tokio::test]
async fn no_fault_that_comes_back_every_time_keeps_an_unused_node_on() {
    const SNAPSHOT: &str =
        "data:{\"type\":\"inflight\",\"data\":\"{\\\"operation\\\":\\\"snapshot\\\"}\"}\n\n";
    let good = Script::default;
    let cases = [
        // A model that does not stop.
        Script {
            pause: Reply::Silence,
            ..good()
        },
        Script {
            pause: Reply::HangUp,
            ..good()
        },
        // The stream ends right after the snapshot.
        Script {
            events: Some(Reply::Http(200, SNAPSHOT)),
            ..good()
        },
        // The final check cannot read a second stream next to the first.
        Script {
            one_stream: true,
            ..good()
        },
    ];
    let seen = join_all(cases.clone().map(|script| async move {
        let mut bench = Bench::new(script).await;
        let timings = &mut bench.settings.timings;
        timings.idle_timeout_ms = 200;
        timings.orphan_timeout_ms = 400;
        timings.pause_timeout_ms = 50;
        timings.snapshot_refresh_ms = 100;
        let agent = Agent::start(&bench.settings);
        let mut link = bench.gateway.agent().await;
        let end = Instant::now() + Duration::from_millis(1900);
        while agent.power.power_offs() == 0 && Instant::now() < end {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let power_offs = agent.power.power_offs();
        agent.stop().await;
        let mut cancelled = 0;
        while let Some(message) = link.next_or_end().await {
            cancelled += u32::from(message == AgentMessage::ShutdownCancelled);
        }
        (power_offs, cancelled)
    }))
    .await;
    let still_on: Vec<_> = cases
        .iter()
        .zip(seen)
        .filter(|(_, (power_offs, _))| *power_offs != 1)
        .map(|(script, (_, cancelled))| format!("{cancelled} cancellations with {script:?}"))
        .collect();
    assert!(still_on.is_empty(), "{still_on:#?}");
}

#[tokio::test]
async fn a_llama_swap_that_answers_only_during_a_shutdown_does_not_keep_the_node_on() {
    let silent = Some(Reply::Http(502, ""));
    // The first times it could be back for good. How often that is tried
    // depends on which of the two timeouts is shorter.
    for (idle_ms, orphan_ms, attempts) in [(200, 300, 1), (400, 200, 2)] {
        let script = Script {
            events: silent,
            ..Script::default()
        };
        let mut bench = Bench::new(script).await;
        bench.settings.timings.idle_timeout_ms = idle_ms;
        bench.settings.timings.orphan_timeout_ms = orphan_ms;
        let agent = Agent::start(&bench.settings);
        let mut link = bench.gateway.agent().await;
        let llama_swap = &bench.llama_swap;
        let mut cancelled = 0;
        let follow = async {
            loop {
                match link.next().await {
                    AgentMessage::ShuttingDown { .. } => {
                        llama_swap.change(|script| script.events = None)
                    }
                    AgentMessage::ShutdownCancelled => {
                        cancelled += 1;
                        llama_swap.change(|script| script.events = silent);
                        llama_swap.end_streams();
                    }
                    _ => {}
                }
            }
        };
        tokio::select! {
            () = follow => {}
            () = eventually("the power-off", || agent.power.power_offs() == 1) => {}
        }
        // Fewer on a machine so busy that the long period is over first.
        assert!((1..=attempts).contains(&cancelled), "{cancelled}");
        agent.stop().await;
    }
}

/// Skips states, and what comes at its own time: is a shutdown announced
/// within `time`?
async fn is_going_off(link: &mut Connection, time: Duration) -> bool {
    let announced = async {
        loop {
            match link.next().await {
                AgentMessage::ShuttingDown { .. } => break,
                AgentMessage::Inference(_) => {}
                other => panic!("{other:?}"),
            }
        }
    };
    tokio::time::timeout(time, announced).await.is_ok()
}

#[tokio::test]
async fn the_long_period_counts_from_the_end_of_an_operation() {
    let bench = Bench::new(Script::default()).await;
    // Idle and orphan timeout are 600 s each.
    let (clocks, _, monotonic) = manual(SystemClock.now());
    let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let finished = Mutex::new(finished);
    agent.power.on_restart(move || {
        let _ = finished.lock().unwrap().recv_timeout(WAIT);
    });
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let service = Service::LlamaSwap;
    let restart = signed_command("c1", Action::RestartService { service });
    link.send(&GatewayMessage::Command(restart));
    assert_eq!(link.update().await.status, CommandStatus::Accepted);

    // The count is lost shortly before the operation ends.
    monotonic.advance(Duration::from_secs(1190));
    bench
        .llama_swap
        .change(|script| script.events = Some(Reply::Http(502, "")));
    bench.llama_swap.end_streams();
    link.state("silence", |state| !state.ready).await;
    monotonic.advance(Duration::from_secs(20));
    finish.send(()).unwrap();
    assert_eq!(link.update().await.status, CommandStatus::Succeeded);
    let time = Duration::from_millis(100);
    assert!(!is_going_off(&mut link, time).await, "too early");
    monotonic.advance(Duration::from_secs(580));
    let reason = link.shutting_down().await;
    assert_eq!(reason, "llama-swap has not answered for 600 s");
    agent.stop().await;
}

/// The operator wants the node off: a command that says so does not give it
/// more time.
#[tokio::test]
async fn a_shutdown_command_does_not_start_the_long_period_again() {
    let script = Script {
        pause: Reply::HangUp,
        ..Script::default()
    };
    let mut bench = Bench::new(script).await;
    bench.settings.timings.orphan_timeout_ms = 900_000;
    let (clocks, _, monotonic) = manual(SystemClock.now());
    let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    // The time to settle passes on the clock of the test too.
    let settle = Duration::from_millis(20);
    monotonic.advance(Duration::from_secs(300));
    link.send(&shutdown_command("c1", false));
    assert_eq!(link.update().await.status, CommandStatus::Accepted);
    link.shutting_down().await;
    monotonic.advance(settle);
    link.cancelled().await;
    assert_eq!(link.update().await.status, CommandStatus::Failed);
    // Idle again, with the same end.
    monotonic.advance(Duration::from_secs(600));
    link.shutting_down().await;
    monotonic.advance(settle);
    link.cancelled().await;
    assert_eq!(agent.power.power_offs(), 0);
    // 1500 s without a request, whatever happened in between.
    monotonic.advance(Duration::from_secs(600));
    link.shutting_down().await;
    monotonic.advance(settle);
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    agent.stop().await;
}

// The agent is stopped by the shutdown it asked for.

#[tokio::test]
async fn an_error_of_a_power_off_that_is_happening_undoes_nothing() {
    let bench = Bench::new(Script::default()).await;
    let agent = Agent::start(&bench.settings);
    let (fail, failed) = std::sync::mpsc::channel::<()>();
    let (failed, begun) = (Mutex::new(failed), Arc::new(Mutex::new(false)));
    let started = Arc::clone(&begun);
    agent.power.fail_power_offs(1);
    agent.power.on_power_off(move || {
        *started.lock().unwrap() = true;
        let _ = failed.lock().unwrap().recv_timeout(WAIT);
    });
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&shutdown_command("c1", false));
    assert_eq!(link.update().await.status, CommandStatus::Accepted);
    link.shutting_down().await;
    eventually("the power-off to begin", || *begun.lock().unwrap()).await;
    let resumed = bench.llama_swap.asked("/api/models/resume");

    // systemd stops the agent and, with it, the `systemctl` it is waiting for.
    agent.ask_to_stop();
    // The agent has heard: it takes no more commands.
    link.send(&shutdown_command("c2", false));
    let update = link.update().await;
    assert_eq!(update.command_id, "c2");
    assert_eq!(update.message.as_deref(), Some("the agent is stopping"));
    fail.send(()).unwrap();
    while let Some(message) = link.next_or_end().await {
        assert!(matches!(message, AgentMessage::Inference(_)), "{message:?}");
    }
    agent.stopped().await;
    assert_eq!(bench.llama_swap.asked("/api/models/resume"), resumed);
    let journal = fs::read_to_string(bench.settings.state_dir.join("commands.jsonl")).unwrap();
    assert!(journal.contains("started"), "{journal}");
    assert!(!journal.contains("failed"), "{journal}");
}

// Clocks.

#[tokio::test]
async fn a_clock_corrected_while_a_command_is_checked_is_read_after_that() {
    let bench = Bench::new(Script::default()).await;
    let now = SystemClock.now();
    let minutes = |minutes: i64| UnixMs(now.0 + minutes * 60_000);
    // Ten minutes behind, until the time server is heard.
    let (clocks, wall, _) = manual(minutes(-10));
    let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
    agent.power.on_clock(move || wall.set(now));
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let expired = Command {
        command_id: "c1".to_owned(),
        node_id: node_id(),
        issued_at: minutes(-10),
        expires_at: minutes(-6),
        action: Action::Shutdown {
            reason: "maintenance".to_owned(),
            force: true,
        },
    };
    let envelope = sign(&expired, "operator", &signing_key());
    link.send(&GatewayMessage::Command(envelope));
    let update = link.update().await;
    assert_eq!(update.status, CommandStatus::Rejected, "{update:?}");
    assert_eq!(update.message.as_deref(), Some("the command has expired"));
    agent.stop().await;
}

#[tokio::test]
async fn a_keep_awake_lasts_a_day_at_most() {
    let bench = Bench::new(Script::default()).await;
    let day = Duration::from_secs(24 * 3600);
    // The clock of the node has not been set since it was made.
    let (clocks, _, monotonic) = manual(UnixMs(0));
    let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.keep_awake(UnixMs(SystemClock.now().0 + 60_000));
    // Heard, since what follows it is answered.
    link.send(&shutdown_command("c1", false));
    link.update().await;
    monotonic.advance(day - Duration::from_secs(1));
    link.quiet_for(Duration::from_millis(50)).await;
    monotonic.advance(Duration::from_secs(1));
    link.shutting_down().await;
    agent.stop().await;
}

// The values of the gateway.

#[tokio::test]
async fn a_welcome_that_makes_no_sense_changes_nothing() {
    let mut bench = Bench::new(Script::default()).await;
    bench.settings.timings.heartbeat_ms = 100;
    bench.settings.timings.telemetry_ms = 100;
    bench.settings.timings.idle_timeout_ms = 1000;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    for value in [u64::MAX, u64::MAX / 1000, 0] {
        link.send(&GatewayMessage::Welcome(Welcome {
            heartbeat_s: value,
            telemetry_s: value,
            idle_timeout_s: value,
            orphan_timeout_s: value,
        }));
    }
    // The intervals of the settings hold: many of each before the node, idle
    // for as long as the settings say, goes off.
    let (mut heartbeats, mut readings) = (0, 0);
    let going_off = async {
        loop {
            match link.any().await.expect("the agent has stopped") {
                AgentMessage::Heartbeat { .. } => heartbeats += 1,
                AgentMessage::Telemetry(_) => readings += 1,
                AgentMessage::ShuttingDown { .. } => break,
                AgentMessage::Inference(_) => {}
                other => panic!("{other:?}"),
            }
        }
    };
    within("the announcement of an idle node", going_off).await;
    assert!(heartbeats >= 3 && readings >= 3, "{heartbeats}, {readings}");
    agent.stop().await;
}
