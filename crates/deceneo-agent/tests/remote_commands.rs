#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Signed commands through the whole agent: from the message of the gateway to
//! what happens to the machine, and back.

mod support;

use std::fs;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use deceneo_agent::settings::Settings;
use deceneo_proto::{Action, AgentMessage, CommandStatus, CommandUpdate, GatewayMessage, Service};
use deceneo_sim::FakeLlamaSwap;
use support::*;

const LONG: Duration = Duration::from_secs(60);
const SHORT: Duration = Duration::from_millis(1);

struct Bench {
    // Holds the files of the node.
    _node: FakeNode,
    sim: FakeLlamaSwap,
    gateway: FakeGateway,
    settings: Settings,
}

impl Bench {
    async fn new(call: Duration) -> Self {
        let node = FakeNode::new();
        let sim = llama_swap(call).await;
        let gateway = FakeGateway::start().await;
        let mut settings = settings(&node, &sim.url());
        settings.gateway_url = gateway.url();
        Self {
            _node: node,
            sim,
            gateway,
            settings,
        }
    }

    fn journal(&self) -> PathBuf {
        self.settings.state_dir.join("commands.jsonl")
    }

    /// What the journal holds at the moment the returned hook is called.
    fn journal_probe(&self) -> (impl Fn() + Send + use<>, Arc<Mutex<String>>) {
        let seen = Arc::new(Mutex::new(String::new()));
        let (path, log) = (self.journal(), Arc::clone(&seen));
        let hook = move || *log.lock().unwrap() = fs::read_to_string(&path).unwrap_or_default();
        (hook, seen)
    }
}

fn restart_command(id: &str) -> GatewayMessage {
    let service = Service::LlamaSwap;
    GatewayMessage::Command(signed_command(id, Action::RestartService { service }))
}

fn accepted(update: &CommandUpdate, id: &str) {
    assert_eq!(update.command_id, id);
    assert_eq!(update.status, CommandStatus::Accepted, "{update:?}");
}

#[tokio::test]
async fn a_signed_shutdown_goes_through_the_same_sequence() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    let (hook, journal) = bench.journal_probe();
    agent.power.on_power_off(hook);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&shutdown_command("c1", false));
    accepted(&link.update().await, "c1");
    assert_eq!(link.shutting_down().await, "maintenance");
    // Reported before the machine goes down.
    let update = link.update().await;
    assert_eq!(update.command_id, "c1");
    assert_eq!(update.status, CommandStatus::Succeeded);
    assert_eq!(agent.power.power_offs(), 1);
    assert!(bench.sim.is_paused());
    // In the journal before the power-off, with its outcome after it.
    let before = journal.lock().unwrap().clone();
    assert!(
        before.contains("\"c1\"") && before.contains("started"),
        "{before}"
    );
    assert!(!before.contains("succeeded"), "{before}");
    let after = fs::read_to_string(bench.journal()).unwrap();
    assert!(after.contains("succeeded"), "{after}");
    agent.stop().await;
}

#[tokio::test]
async fn a_shutdown_while_a_request_runs_needs_force() {
    let bench = Bench::new(LONG).await;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let call = Call::start(&bench.sim).await;
    link.state("the call", |state| state.in_flight == 1).await;

    link.send(&shutdown_command("c1", false));
    let update = link.update().await;
    assert_eq!(update.status, CommandStatus::Rejected);
    assert_eq!(update.message.as_deref(), Some("1 requests in flight"));
    assert_eq!(agent.power.power_offs(), 0);

    link.send(&shutdown_command("c2", true));
    accepted(&link.update().await, "c2");
    link.shutting_down().await;
    assert_eq!(link.update().await.status, CommandStatus::Succeeded);
    assert_eq!(agent.power.power_offs(), 1);
    assert!(call.answer().await.starts_with("HTTP/1.1 502"));
    agent.stop().await;
}

#[tokio::test]
async fn a_request_that_arrives_in_the_meantime_fails_the_command() {
    let mut bench = Bench::new(LONG).await;
    bench.settings.timings.settle_ms = 1000;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&shutdown_command("c1", false));
    accepted(&link.update().await, "c1");
    link.shutting_down().await;
    let _call = Call::start(&bench.sim).await;
    link.cancelled().await;
    let update = link.update().await;
    assert_eq!(update.command_id, "c1");
    assert_eq!(update.status, CommandStatus::Failed);
    assert_eq!(update.message.as_deref(), Some("a request arrived"));
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn a_shutdown_that_fails_is_reported_as_failed() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    agent.power.fail_power_offs(1);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&shutdown_command("c1", false));
    accepted(&link.update().await, "c1");
    link.shutting_down().await;
    assert!(link.cancelled().await.ready);
    let update = link.update().await;
    assert_eq!(update.status, CommandStatus::Failed);
    let message = update.message.unwrap();
    assert!(message.contains("a package is being upgraded"), "{message}");
    agent.stop().await;
}

#[tokio::test]
async fn an_unsynchronised_clock_refuses_commands() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    agent.power.set_clock_synced(false);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&shutdown_command("c1", true));
    let update = link.update().await;
    assert_eq!(update.status, CommandStatus::Rejected);
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn an_altered_command_does_nothing() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let GatewayMessage::Command(mut envelope) = shutdown_command("c1", false) else {
        unreachable!();
    };
    let GatewayMessage::Command(other) = shutdown_command("c1", true) else {
        unreachable!();
    };
    envelope.payload = other.payload;
    link.send(&GatewayMessage::Command(envelope));
    let update = link.update().await;
    assert_eq!(update.command_id, "c1");
    assert_eq!(update.status, CommandStatus::Rejected);
    assert_eq!(agent.power.power_offs(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn restarts_llama_swap_once_per_command() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    let (hook, journal) = bench.journal_probe();
    agent.power.on_restart(hook);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    let command = restart_command("c1");
    link.send(&command);
    accepted(&link.update().await, "c1");
    assert_eq!(link.update().await.status, CommandStatus::Succeeded);
    assert_eq!(agent.power.restarts(), 1);
    let before = journal.lock().unwrap().clone();
    assert!(before.contains("started"), "{before}");
    agent.stop().await;

    // The same envelope, after the agent has started again.
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.send(&command);
    let update = link.update().await;
    assert_eq!(update.command_id, "c1");
    assert_eq!(update.status, CommandStatus::Rejected);
    assert_eq!(agent.power.restarts(), 0);
    agent.stop().await;
}

#[tokio::test]
async fn an_operation_under_way_keeps_the_node_on() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.idle_timeout_ms = 100;
    let agent = Agent::start(&bench.settings);
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let finished = Mutex::new(finished);
    agent.power.on_restart(move || {
        // Ends when the test says so.
        let _ = finished.lock().unwrap().recv_timeout(WAIT);
    });
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&restart_command("c1"));
    accepted(&link.update().await, "c1");
    link.quiet_for(Duration::from_millis(300)).await;
    finish.send(()).unwrap();
    assert_eq!(link.update().await.status, CommandStatus::Succeeded);
    link.shutting_down().await;
    agent.stop().await;
}

#[tokio::test]
async fn commands_wait_for_each_other_and_not_too_many() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let finished = Mutex::new(finished);
    agent.power.on_restart(move || {
        let _ = finished.lock().unwrap().recv_timeout(WAIT);
    });
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&restart_command("first"));
    accepted(&link.update().await, "first");
    for index in 0..17 {
        link.send(&GatewayMessage::Command(signed_command(
            &format!("c{index}"),
            Action::CollectDiagnostics,
        )));
    }
    // Sixteen can wait. The other is told at once.
    let update = link.update().await;
    assert_eq!(update.command_id, "c16");
    assert_eq!(update.status, CommandStatus::Rejected);
    finish.send(()).unwrap();
    assert_eq!(link.update().await.command_id, "first");
    for index in 0..16 {
        for status in [CommandStatus::Accepted, CommandStatus::Succeeded] {
            let update = link.update().await;
            assert_eq!(update.command_id, format!("c{index}"));
            assert_eq!(update.status, status);
        }
    }
    agent.stop().await;
}

#[tokio::test]
async fn a_shutdown_accepted_while_stopping_does_not_happen() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    let (decide, decided) = std::sync::mpsc::channel::<()>();
    let (decided, asked) = (Mutex::new(decided), Arc::new(Mutex::new(false)));
    let reached = Arc::clone(&asked);
    agent.power.on_clock(move || {
        *reached.lock().unwrap() = true;
        let _ = decided.lock().unwrap().recv_timeout(WAIT);
    });
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&shutdown_command("c1", false));
    eventually("the decision", || *asked.lock().unwrap()).await;
    link.send(&shutdown_command("c2", false));
    // Answered only when it has been told to stop: c2 was still waiting.
    agent.ask_to_stop();
    let update = link.update().await;
    assert_eq!(update.command_id, "c2");
    assert_eq!(update.status, CommandStatus::Rejected);
    decide.send(()).unwrap();
    accepted(&link.update().await, "c1");
    let update = link.update().await;
    assert_eq!(update.status, CommandStatus::Failed);
    assert_eq!(update.message.as_deref(), Some("the agent is stopping"));
    let power = Arc::clone(&agent.power);
    agent.stopped().await;
    assert_eq!(power.power_offs(), 0);
}

#[tokio::test]
async fn an_outcome_waits_for_the_connection() {
    let bench = Bench::new(SHORT).await;
    let agent = Agent::start(&bench.settings);
    let (finish, finished) = std::sync::mpsc::channel::<()>();
    let finished = Mutex::new(finished);
    agent.power.on_restart(move || {
        let _ = finished.lock().unwrap().recv_timeout(WAIT);
    });
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    link.send(&restart_command("c1"));
    accepted(&link.update().await, "c1");
    // The gateway goes away while the command runs.
    let address = bench.gateway.address();
    link.close(4408).await;
    drop(bench.gateway);
    finish.send(()).unwrap();
    eventually("the restart", || agent.power.restarts() == 1).await;
    let journal = bench.settings.state_dir.join("commands.jsonl");
    eventually("the outcome", || {
        fs::read_to_string(&journal).unwrap().contains("succeeded")
    })
    .await;

    let gateway = FakeGateway::start_at(address).await;
    let mut link = gateway.agent().await;
    let AgentMessage::Inference(_) = link.next().await else {
        panic!("the state comes first");
    };
    let update = link.update().await;
    assert_eq!(update.command_id, "c1");
    assert_eq!(update.status, CommandStatus::Succeeded);
    agent.stop().await;
}

#[tokio::test]
async fn diagnostics_are_short_and_say_how_it_is_going() {
    let bench = Bench::new(LONG).await;
    let agent = Agent::start(&bench.settings);
    let mut link = bench.gateway.agent().await;
    link.ready().await;
    bench.sim.set_ready(false);
    link.state("silence", |state| !state.ready).await;
    bench.sim.set_ready(true);
    link.ready().await;
    let _call = Call::start(&bench.sim).await;
    link.state("the model", |state| {
        state.models.iter().any(|model| model.state == "ready")
    })
    .await;
    let command = signed_command("c1", Action::CollectDiagnostics);
    link.send(&GatewayMessage::Command(command));
    accepted(&link.update().await, "c1");
    let update = link.update().await;
    assert_eq!(update.status, CommandStatus::Succeeded);
    let text = update.message.unwrap();
    // More would be cut by the gateway.
    assert!(text.len() <= 256, "{}: {text}", text.len());
    for part in [
        concat!("agent ", env!("CARGO_PKG_VERSION")),
        "kernel 7.0.0-56-generic",
        "up 123",
        "1 in flight",
        MODEL,
        "last error: llama-swap: ",
    ] {
        assert!(text.contains(part), "{part:?} is missing: {text}");
    }
    agent.stop().await;
}
