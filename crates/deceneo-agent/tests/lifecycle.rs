#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The whole agent, between a gateway played by the test and the simulated
//! llama-swap: starting, reporting, powering off when idle, and giving it up.

mod support;

use std::sync::Arc;
use std::time::{Duration, Instant};

use deceneo_agent::clock::Clocks;
use deceneo_agent::settings::Settings;
use deceneo_agent::watchdog::Watchdog;
use deceneo_proto::{
    AgentMessage, Clock, CommandStatus, GatewayMessage, ManualClock, PROTOCOL_VERSION, SystemClock,
    UnixMs, Welcome,
};
use deceneo_sim::{FakeLlamaSwap, FakeOptions};
use support::*;
use tokio_util::sync::CancellationToken;

/// A call that lasts longer than any test.
const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(1);

struct Bench {
    node: FakeNode,
    sim: Arc<FakeLlamaSwap>,
    gateway: FakeGateway,
    settings: Settings,
}

impl Bench {
    /// Calls take `call`; nothing makes the node go off.
    async fn new(call: Duration) -> Self {
        let node = FakeNode::new();
        let sim = Arc::new(llama_swap(call).await);
        let gateway = FakeGateway::start().await;
        let mut settings = settings(&node, &sim.url());
        settings.gateway_url = gateway.url();
        Self {
            node,
            sim,
            gateway,
            settings,
        }
    }

    /// The node goes off when idle for `idle_ms`.
    async fn idle_after(idle_ms: u64, call: Duration) -> Self {
        let mut bench = Self::new(call).await;
        bench.settings.timings.idle_timeout_ms = idle_ms;
        bench
    }

    fn start(&self) -> Agent {
        Agent::start(&self.settings)
    }

    /// Makes `power_off` remember whether llama-swap was paused.
    fn watch_pause(&self, agent: &Agent) -> Arc<std::sync::Mutex<Vec<bool>>> {
        let seen = Arc::new(std::sync::Mutex::new(Vec::new()));
        let (sim, log) = (Arc::clone(&self.sim), Arc::clone(&seen));
        agent
            .power
            .on_power_off(move || log.lock().unwrap().push(sim.is_paused()));
        seen
    }
}

// Reporting.

#[tokio::test]
async fn resumes_llama_swap_on_start() {
    let bench = Bench::new(SHORT).await;
    pause(&bench.sim).await;
    // It starts after the agent, as it may at boot.
    bench.sim.set_ready(false);
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.state("silence", |state| !state.ready).await;
    assert!(bench.sim.is_paused());
    bench.sim.set_ready(true);
    link.ready().await;
    assert!(!bench.sim.is_paused());
    agent.stop().await;
}

/// `POST /api/models/pause`, as the agent did before the last power-off.
async fn pause(sim: &FakeLlamaSwap) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let address = sim.url().strip_prefix("http://").unwrap().to_owned();
    let mut stream = tokio::net::TcpStream::connect(&address).await.unwrap();
    let request =
        format!("POST /api/models/pause HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\r\n");
    stream.write_all(request.as_bytes()).await.unwrap();
    let mut answer = String::new();
    stream.read_to_string(&mut answer).await.unwrap();
    assert!(sim.is_paused());
}

#[tokio::test]
async fn says_hello_and_then_what_llama_swap_is_doing() {
    let bench = Bench::new(SHORT).await;
    let agent = bench.start();
    let mut link = bench.gateway.connection().await;
    let AgentMessage::Hello(hello) = link.any().await.unwrap() else {
        panic!("not hello");
    };
    assert_eq!(hello.protocol_version, PROTOCOL_VERSION);
    assert_eq!(hello.node_id, node_id());
    assert_eq!(hello.boot_id, "5a3c1f0e-0000-4000-8000-000000000001");
    assert_eq!(hello.hostname, "node-a.example");
    assert_eq!(hello.agent_version, env!("CARGO_PKG_VERSION"));
    let Some(AgentMessage::Inference(_)) = link.any().await else {
        panic!("not the state");
    };
    agent.stop().await;
}

#[tokio::test]
async fn reports_inference_changes() {
    let bench = Bench::new(LONG).await;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    let state = link.ready().await;
    assert_eq!((state.in_flight, state.models.len()), (0, 0));

    let call = Call::start(&bench.sim).await;
    let state = link
        .state("the model", |state| {
            state.models.iter().any(|model| model.state == "ready")
        })
        .await;
    assert_eq!(state.in_flight, 1);
    assert_eq!(state.models[0].name, MODEL);
    drop(call);
    link.state("the end of the call", |state| state.in_flight == 0)
        .await;

    // Unknown: not ready, and no count to believe.
    bench.sim.set_ready(false);
    let state = link.state("silence", |state| !state.ready).await;
    assert!(state.models.is_empty());
    agent.stop().await;
}

#[tokio::test]
async fn sends_heartbeats_and_telemetry() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.heartbeat_ms = 100;
    bench.settings.timings.telemetry_ms = 100;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    let (mut heartbeats, mut readings) = (0, 0);
    let two_of_each = async {
        while heartbeats < 2 || readings < 2 {
            match link.any().await.unwrap() {
                AgentMessage::Heartbeat { uptime_s } => {
                    assert!((1234..1240).contains(&uptime_s), "{uptime_s}");
                    heartbeats += 1;
                }
                AgentMessage::Telemetry(telemetry) => {
                    assert_eq!(telemetry.cpu_temp_c, Some(47.125));
                    assert_eq!(telemetry.wake_on_lan, Some(true));
                    readings += 1;
                }
                _ => {}
            }
        }
    };
    within("two heartbeats and two readings", two_of_each).await;
    agent.stop().await;
}

// The connection.

#[tokio::test]
async fn reconnects_after_gateway_restart() {
    let mut bench = Bench::new(LONG).await;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let _call = Call::start(&bench.sim).await;
    link.state("the call", |state| state.in_flight == 1).await;

    let address = bench.gateway.address();
    drop(link);
    drop(bench.gateway);
    // Refused for a while.
    tokio::time::sleep(Duration::from_millis(50)).await;
    bench.gateway = FakeGateway::start_at(address).await;
    // The state is said again although it has not changed.
    let mut link = bench.gateway.agent().await;
    let AgentMessage::Inference(state) = link.next().await else {
        panic!("not the state");
    };
    assert!(state.ready);
    assert_eq!(state.in_flight, 1);
    agent.stop().await;
}

#[tokio::test]
async fn the_code_of_the_gateway_decides_when_to_come_back() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.backoff_min_ms = 10;
    bench.settings.timings.backoff_max_ms = 1200;
    let longest = Duration::from_millis(1200);
    let agent = bench.start();
    // One of the codes that will not change by itself; `link.rs` has them all.
    let link = bench.gateway.agent().await;
    let closed = Instant::now();
    link.close(4403).await;
    let link = bench.gateway.agent().await;
    assert!(closed.elapsed() >= longest);
    // Asked to come back: at once, whatever the wait was before.
    let closed = Instant::now();
    link.close(4410).await;
    bench.gateway.agent().await;
    assert!(closed.elapsed() < longest);
    agent.stop().await;
}

#[tokio::test]
async fn a_gateway_that_vanished_is_noticed() {
    let mut bench = Bench::new(SHORT).await;
    // It is given up after three of these without a word.
    bench.settings.timings.heartbeat_ms = 200;
    let agent = bench.start();
    // Still open as far as TCP knows, but nobody reads it.
    let vanished = bench.gateway.socket().await;
    let mut link = bench.gateway.agent().await;
    drop(vanished);
    // One that has nothing to say, but is there, is kept.
    link.ready().await;
    link.quiet_for(Duration::from_millis(900)).await;
    agent.stop().await;
}

#[tokio::test]
async fn messages_it_cannot_use_are_skipped_unless_they_are_too_big() {
    let bench = Bench::new(SHORT).await;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    for text in [
        r#"{"type":"pair_start","model":"x"}"#,
        r#"{"type":"keep_awake"}"#,
        "not json",
    ] {
        link.send_text(text.to_owned());
    }
    // Still the same connection, and it still works.
    link.send(&GatewayMessage::Command(signed_command(
        "c1",
        deceneo_proto::Action::CollectDiagnostics,
    )));
    assert_eq!(link.update().await.command_id, "c1");

    link.send_text("x".repeat(256 * 1024 + 1));
    bench.gateway.agent().await;
    agent.stop().await;
}

#[tokio::test]
async fn welcome_replaces_the_timings_and_zero_does_not() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.heartbeat_ms = 600_000;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&GatewayMessage::Welcome(Welcome {
        heartbeat_s: 1,
        telemetry_s: 0,
        idle_timeout_s: 0,
        orphan_timeout_s: 0,
    }));
    // A zero taken at its word would power the node off at once.
    let started = Instant::now();
    loop {
        match link.any().await.unwrap() {
            AgentMessage::Heartbeat { .. } => break,
            AgentMessage::Telemetry(_) | AgentMessage::Inference(_) => {}
            other => panic!("{other:?}"),
        }
    }
    assert!(started.elapsed() > Duration::from_millis(500));

    link.send(&GatewayMessage::Welcome(Welcome {
        heartbeat_s: 1,
        telemetry_s: 1,
        idle_timeout_s: 1,
        orphan_timeout_s: 1,
    }));
    link.shutting_down().await;
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    agent.stop().await;
}

// Powering off.

#[tokio::test]
async fn power_off_sequence() {
    let mut bench = Bench::idle_after(50, SHORT).await;
    bench.settings.timings.settle_ms = 100;
    let agent = bench.start();
    let paused = bench.watch_pause(&agent);
    let mut link = bench.gateway.agent().await;
    let reason = link.shutting_down().await;
    let announced = Instant::now();
    assert!(reason.starts_with("no requests for"), "{reason}");
    // The gateway hears of it before llama-swap begins to refuse.
    assert!(!bench.sim.is_paused());

    eventually("the power-off", || agent.power.power_offs() == 1).await;
    assert!(
        announced.elapsed() >= Duration::from_millis(80),
        "no settle"
    );
    assert_eq!(*paused.lock().unwrap(), [true]);

    // The machine takes its time: nothing is announced twice or undone.
    link.state("the pause", |state| !state.ready).await;
    link.quiet_for(Duration::from_millis(200)).await;
    assert_eq!(agent.power.power_offs(), 1);
    assert!(bench.sim.is_paused());
    agent.stop().await;
}

#[tokio::test]
async fn a_request_keeps_the_node_on() {
    let bench = Bench::idle_after(100, LONG).await;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let call = Call::start(&bench.sim).await;
    link.state("the model", |state| {
        state.models.iter().any(|model| model.state == "ready")
    })
    .await;
    link.quiet_for(Duration::from_millis(300)).await;
    // The period starts when it ends.
    drop(call);
    link.state("the end", |state| state.in_flight == 0).await;
    let ended = Instant::now();
    link.shutting_down().await;
    assert!(ended.elapsed() >= Duration::from_millis(80));
    agent.stop().await;
}

#[tokio::test]
async fn request_arriving_before_pause_aborts_power_off() {
    let mut bench = Bench::idle_after(100, Duration::from_millis(150)).await;
    bench.settings.timings.settle_ms = 1000;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    // Sent by the gateway before it read the announcement.
    let call = Call::start(&bench.sim).await;
    let state = link.cancelled().await;
    assert!(state.ready);
    assert_eq!(state.in_flight, 1);
    // It is served to its end.
    let answer = call.answer().await;
    assert!(answer.starts_with("HTTP/1.1 200"), "{answer}");
    assert_eq!(agent.power.power_offs(), 0);

    // And the node goes off when it is idle again.
    link.shutting_down().await;
    agent.stop().await;
}

#[tokio::test]
async fn keep_awake_during_the_settle_time_aborts_power_off() {
    let mut bench = Bench::idle_after(50, SHORT).await;
    bench.settings.timings.settle_ms = 1000;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    let until = UnixMs(SystemClock.now().0 + 400);
    link.keep_awake(until);
    assert!(link.cancelled().await.ready);
    assert!(!bench.sim.is_paused());
    // It holds until it expires, by itself.
    link.shutting_down().await;
    let left = until.0 - SystemClock.now().0;
    // The two clocks round their milliseconds on their own.
    assert!(left <= 2, "{left} ms too early");
    agent.stop().await;
}

#[tokio::test]
async fn final_check_uses_a_fresh_snapshot() {
    let mut bench = Bench::idle_after(100, LONG).await;
    bench.settings.timings.settle_ms = 100;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    // The agent never hears of this call: for all it knows the node is idle.
    bench.sim.set_losing_events(true);
    let _call = Call::start(&bench.sim).await;
    link.shutting_down().await;
    let state = link.cancelled().await;
    assert_eq!(state.in_flight, 1);
    assert!(!bench.sim.is_paused());
    assert_eq!(bench.sim.in_flight(), 1, "the call was cut");
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn lost_remove_does_not_keep_the_node_on() {
    let mut bench = Bench::idle_after(100, LONG).await;
    bench.settings.timings.snapshot_refresh_ms = 100;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let call = Call::start(&bench.sim).await;
    link.state("the call", |state| state.in_flight == 1).await;
    bench.sim.set_losing_events(true);
    drop(call);
    link.shutting_down().await;
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    agent.stop().await;
}

#[tokio::test]
async fn failed_power_off_resumes_llama_swap() {
    let bench = Bench::idle_after(150, SHORT).await;
    let agent = bench.start();
    agent.power.fail_power_offs(1);
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    let state = link.cancelled().await;
    let cancelled = Instant::now();
    // Said only when it is true.
    assert!(state.ready);
    assert!(!bench.sim.is_paused());
    assert_eq!(agent.power.power_offs(), 1);

    // Another try after another idle period, not at once.
    link.shutting_down().await;
    assert!(cancelled.elapsed() >= Duration::from_millis(120));
    eventually("the second try", || agent.power.power_offs() == 2).await;
    link.state("the pause", |state| !state.ready).await;
    agent.stop().await;
}

#[tokio::test]
async fn a_machine_that_stays_up_is_put_back_to_work() {
    let mut bench = Bench::idle_after(150, SHORT).await;
    bench.settings.timings.power_off_grace_ms = 100;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    assert!(link.cancelled().await.ready);
    assert!(!bench.sim.is_paused());
    link.shutting_down().await;
    agent.stop().await;
}

#[tokio::test]
async fn keeps_running_without_gateway() {
    let mut bench = Bench::idle_after(100, SHORT).await;
    // Nobody has ever listened there.
    bench.settings.gateway_url = "ws://127.0.0.1:1".to_owned();
    bench.settings.timings.settle_ms = 60_000;
    let agent = bench.start();
    let paused = bench.watch_pause(&agent);
    // Without a connection there is nobody to give time to.
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    assert_eq!(*paused.lock().unwrap(), [true]);
    agent.stop().await;
}

#[tokio::test]
async fn reconnecting_during_the_sequence_repeats_the_announcement() {
    let bench = Bench::idle_after(50, SHORT).await;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    link.close(4410).await;
    // Before the state, or the gateway could send it a call.
    let mut link = bench.gateway.agent().await;
    let AgentMessage::ShuttingDown { .. } = link.next().await else {
        panic!("not said again");
    };
    agent.stop().await;
}

#[tokio::test]
async fn stopping_before_the_power_off_cancels_it() {
    let mut bench = Bench::idle_after(50, SHORT).await;
    bench.settings.timings.settle_ms = 60_000;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    agent.ask_to_stop();
    assert!(link.cancelled().await.ready);
    assert_eq!(link.next_or_end().await, None);
    assert!(!bench.sim.is_paused());
    assert_eq!(agent.power.power_offs(), 0);
    agent.stopped().await;
}

#[tokio::test]
async fn stopping_after_the_power_off_undoes_nothing() {
    let bench = Bench::idle_after(50, SHORT).await;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    // The machine is going down, and systemd stops the agent.
    agent.ask_to_stop();
    while let Some(message) = link.next_or_end().await {
        assert!(matches!(message, AgentMessage::Inference(_)), "{message:?}");
    }
    agent.stopped().await;
    assert!(bench.sim.is_paused());
}

// llama-swap that does not answer.

#[tokio::test]
async fn a_silent_llama_swap_is_restarted_once_and_then_the_node_goes_off() {
    let mut bench = Bench::idle_after(1, SHORT).await;
    bench.settings.timings.llama_swap_restart_ms = 50;
    bench.settings.timings.orphan_timeout_ms = 1000;
    bench.sim.set_ready(false);
    let agent = bench.start();
    let started = Instant::now();
    let mut link = bench.gateway.agent().await;
    eventually("the restart", || agent.power.restarts() == 1).await;
    assert_eq!(agent.power.power_offs(), 0, "the idle timeout was used");
    let reason = link.shutting_down().await;
    assert!(
        reason.starts_with("llama-swap has not answered"),
        "{reason}"
    );
    assert!(started.elapsed() >= Duration::from_millis(1000));
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    assert_eq!(agent.power.restarts(), 1);
    agent.stop().await;
}

#[tokio::test]
async fn a_llama_swap_that_answers_again_cancels_the_power_off() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.orphan_timeout_ms = 100;
    bench.settings.timings.settle_ms = 1000;
    bench.sim.set_ready(false);
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    bench.sim.set_ready(true);
    if !link.cancelled().await.ready {
        link.ready().await;
    }
    assert_eq!(agent.power.power_offs(), 0);
    assert!(!bench.sim.is_paused());
    agent.stop().await;
}

#[tokio::test]
async fn a_llama_swap_that_refuses_the_key_is_not_restarted() {
    let mut bench = Bench::new(SHORT).await;
    let sim = FakeLlamaSwap::start(FakeOptions {
        models: vec![MODEL.to_owned()],
        api_key: Some("right".to_owned()),
        ..FakeOptions::default()
    })
    .await;
    bench.settings.llama_swap_url = sim.url();
    bench.settings.timings.llama_swap_restart_ms = 20;
    bench.settings.timings.orphan_timeout_ms = 200;
    let agent = bench.start();
    // It is serving others for all we know, and a restart would cut them.
    eventually("the power-off", || agent.power.power_offs() == 1).await;
    assert_eq!(agent.power.restarts(), 0);
    agent.stop().await;
}

// A node that could not be woken.

#[tokio::test]
async fn wake_on_lan_off_keeps_the_node_on() {
    let bench = Bench::idle_after(50, SHORT).await;
    bench.node.set_wake_on_lan(false);
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.quiet_for(Duration::from_millis(300)).await;
    // Not even with force.
    link.send(&shutdown_command("c1", true));
    let update = link.update().await;
    assert_eq!(update.status, deceneo_proto::CommandStatus::Rejected);
    let message = update.message.unwrap();
    assert!(message.starts_with("Wake-on-LAN is disabled"), "{message}");
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn wake_on_lan_is_read_again_at_the_last_moment() {
    let mut bench = Bench::idle_after(50, SHORT).await;
    bench.settings.timings.telemetry_ms = 600_000;
    bench.settings.timings.settle_ms = 200;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.shutting_down().await;
    bench.node.set_wake_on_lan(false);
    link.cancelled().await;
    // And from now on it is known.
    link.quiet_for(Duration::from_millis(200)).await;
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

// The clocks.

#[tokio::test]
async fn only_the_monotonic_clock_counts() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.idle_timeout_ms = 900_000;
    let hour = 3_600_000;
    let now = SystemClock.now();
    let wall = Arc::new(ManualClock::new(now));
    let monotonic = Arc::new(ManualClock::new(UnixMs(0)));
    let clocks = Clocks {
        wall: wall.clone(),
        monotonic: monotonic.clone(),
    };
    let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    // Ten minutes from now, whatever happens to the wall clock later.
    link.keep_awake(UnixMs(now.0 + 600_000));
    for jump in [5 * hour, -5 * hour, 0] {
        wall.set(UnixMs(now.0 + jump));
        link.quiet_for(Duration::from_millis(50)).await;
    }
    monotonic.advance(Duration::from_secs(899));
    link.quiet_for(Duration::from_millis(50)).await;
    monotonic.advance(Duration::from_secs(1));
    link.shutting_down().await;
    agent.stop().await;
}

#[tokio::test]
async fn keep_awake_lasts_what_was_left_of_it_when_it_arrived() {
    let bench = Bench::idle_after(1000, SHORT).await;
    let now = SystemClock.now();
    let wall = Arc::new(ManualClock::new(now));
    let monotonic = Arc::new(ManualClock::new(UnixMs(0)));
    let clocks = Clocks {
        wall: wall.clone(),
        monotonic: monotonic.clone(),
    };
    let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    // Expired already: it means nothing.
    link.keep_awake(UnixMs(now.0 - 1));
    link.keep_awake(UnixMs(now.0 + 60_000));
    // Read, since what follows it is answered.
    link.send(&GatewayMessage::Command(signed_command(
        "c1",
        deceneo_proto::Action::CollectDiagnostics,
    )));
    link.update().await;
    link.update().await;
    wall.set(UnixMs(now.0 + 3_600_000));
    monotonic.advance(Duration::from_secs(59));
    link.quiet_for(Duration::from_millis(50)).await;
    monotonic.advance(Duration::from_secs(1));
    link.shutting_down().await;
    agent.stop().await;
}

/// The gateway is the only one who asks, so what it says last holds: sooner
/// than before, later, or not at all any more.
#[tokio::test]
async fn the_last_word_of_the_gateway_on_staying_on_holds() {
    let hour = 3_600_000;
    for (last, until) in [("sooner", 2 * hour), ("later", 6 * hour), ("over", 0)] {
        let mut bench = Bench::new(SHORT).await;
        bench.settings.timings.idle_timeout_ms = 900_000;
        let now = SystemClock.now();
        let monotonic = Arc::new(ManualClock::new(UnixMs(0)));
        let clocks = Clocks {
            wall: Arc::new(ManualClock::new(now)),
            monotonic: monotonic.clone(),
        };
        let agent = Agent::start_with(&bench.settings, Arc::default(), clocks);
        let mut link = bench.gateway.agent().await;
        link.ready().await;
        link.keep_awake(UnixMs(now.0 + 4 * hour));
        link.heard().await;
        monotonic.advance(Duration::from_secs(3600));
        link.quiet_for(Duration::from_millis(50)).await;

        link.keep_awake(UnixMs(if until == 0 { 0 } else { now.0 + until }));
        if until > 0 {
            // From when it arrives, by a wall clock that has not moved.
            link.heard().await;
            let left = Duration::from_millis(until.unsigned_abs());
            monotonic.advance(left - Duration::from_secs(1));
            link.quiet_for(Duration::from_millis(50)).await;
            monotonic.advance(Duration::from_secs(1));
        }
        let reason = link.shutting_down().await;
        assert!(reason.starts_with("no requests for"), "{last}: {reason}");
        agent.stop().await;
    }
}

/// It comes again with every connection: that is no reason to give up a
/// shutdown ordered after it.
#[tokio::test]
async fn the_same_keep_awake_again_does_not_stop_a_shutdown() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.settle_ms = 300;
    let agent = bench.start();
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let until = UnixMs(SystemClock.now().0 + 3_600_000);
    link.keep_awake(until);
    link.send(&shutdown_command("c1", false));
    link.update().await;
    link.shutting_down().await;
    link.keep_awake(until);
    // A cancellation would come first.
    assert_eq!(link.update().await.status, CommandStatus::Succeeded);
    assert_eq!(agent.power.power_offs(), 1);
    agent.stop().await;
}

// systemd.

#[tokio::test]
async fn the_main_loop_feeds_the_watchdog() {
    let bench = Bench::new(SHORT).await;
    let path = bench.node.dir().join("notify");
    let systemd = tokio::net::UnixDatagram::bind(&path).unwrap();
    let limit = Some(Duration::from_millis(40));
    let watchdog = Watchdog::new(path.as_os_str(), limit).unwrap();
    let stop = CancellationToken::new();
    let agent = tokio::spawn(deceneo_agent::run(
        bench.settings.clone(),
        Arc::new(FakePower::default()),
        Clocks::system(),
        watchdog,
        stop.clone(),
    ));
    let mut buffer = [0; 64];
    for expected in ["READY=1", "WATCHDOG=1", "WATCHDOG=1", "WATCHDOG=1"] {
        let length = within("a sign of life", systemd.recv(&mut buffer))
            .await
            .unwrap();
        assert_eq!(&buffer[..length], expected.as_bytes());
    }
    stop.cancel();
    within("the agent to stop", agent).await.unwrap().unwrap();
}

#[tokio::test]
async fn settings_that_cannot_work_stop_the_agent_at_once() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.gateway_url = "ws://gateway.lan:7443".to_owned();
    let result = deceneo_agent::run(
        bench.settings,
        Arc::new(FakePower::default()),
        Clocks::system(),
        Watchdog::disabled(),
        CancellationToken::new(),
    );
    let error = within("the refusal", result).await.unwrap_err();
    assert!(error.to_string().contains("gateway_url"), "{error}");
}
