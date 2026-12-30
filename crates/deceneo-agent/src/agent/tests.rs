//! What the main loop does with a connection that dies at a bad moment, and
//! with a llama-swap that is silent. The test plays the writer and the
//! watcher, so it decides what was written and what was heard.

use std::io;

use deceneo_proto::ManualClock;

use super::*;
use crate::link::Outgoing;

struct NoPower;

impl Power for NoPower {
    fn power_off(&self) -> io::Result<()> {
        Ok(())
    }

    fn restart_service(&self, _: Service) -> io::Result<()> {
        Ok(())
    }

    fn clock_synced(&self) -> bool {
        true
    }
}

/// An agent that nobody runs, on files that do not exist but for its boot id.
fn agent() -> Agent {
    agent_with(Clocks::system())
}

fn agent_with(clocks: Clocks) -> Agent {
    let text = r#"
node_id = "node-b"
gateway_url = "ws://127.0.0.1:1"
llama_swap_url = "http://127.0.0.1:1"
lan_interface = "eth0"
state_dir = "/nonexistent"
boot_id_path = "/proc/sys/kernel/random/boot_id"

[llama_swap_unit]
name = "llama-swap.service"
"#;
    let settings = Settings::parse(text).unwrap();
    let llama_swap = llama_swap::follow(&settings).unwrap();
    Agent::new(
        &settings,
        Arc::new(NoPower),
        clocks,
        llama_swap.handle.clone(),
    )
    .unwrap()
}

fn update(id: &str) -> CommandUpdate {
    CommandUpdate {
        command_id: id.to_owned(),
        status: CommandStatus::Succeeded,
        message: None,
    }
}

/// Writes everything that is waiting: the ids of the updates among it.
fn write(outgoing: &mut mpsc::Receiver<Outgoing>) -> Vec<String> {
    let mut ids = Vec::new();
    while let Ok(Outgoing { message, written }) = outgoing.try_recv() {
        if let AgentMessage::CommandUpdate(update) = message {
            ids.push(update.command_id);
        }
        if let Some(written) = written {
            let _ = written.send(());
        }
    }
    ids
}

/// Lets the agent hear how its messages went.
async fn settle(agent: &mut Agent) {
    while let Some(done) = agent.jobs.join_next().await {
        agent.done(done.unwrap());
    }
}

#[tokio::test]
async fn an_update_counts_as_sent_only_once_it_is_written() {
    let mut agent = agent();
    let (outbox, mut first) = Outbox::new();
    agent.opened(outbox);
    agent.report(update("c1"));
    assert_eq!(write(&mut first), ["c1"]);
    settle(&mut agent).await;
    // The connection dies with these two still to be written, before the agent
    // knows.
    agent.report(update("c2"));
    drop(first);
    agent.report(update("c3"));
    agent.closed();
    agent.report(update("c4"));
    settle(&mut agent).await;

    let (outbox, mut second) = Outbox::new();
    agent.opened(outbox);
    assert_eq!(write(&mut second), ["c2", "c3", "c4"]);
    settle(&mut agent).await;

    let (outbox, mut third) = Outbox::new();
    agent.opened(outbox);
    assert!(write(&mut third).is_empty(), "sent again although written");
}

#[tokio::test]
async fn the_updates_that_wait_are_limited() {
    let mut agent = agent();
    for index in 0..MAX_UNSENT_UPDATES + 10 {
        agent.report(update(&format!("c{index}")));
    }
    let (outbox, mut outgoing) = Outbox::new();
    agent.opened(outbox);
    // The newest are kept, and there is room for all of them at once.
    let ids = write(&mut outgoing);
    let newest = (10..MAX_UNSENT_UPDATES + 10).map(|index| format!("c{index}"));
    assert_eq!(ids, newest.collect::<Vec<_>>());
    assert!(agent.outbox.is_some());
    settle(&mut agent).await;
    assert!(agent.unsent.is_empty());
}

#[tokio::test]
async fn only_the_time_without_any_answer_leads_to_a_restart() {
    let monotonic = Arc::new(ManualClock::new(UnixMs(0)));
    let mut agent = agent_with(Clocks {
        wall: Arc::new(ManualClock::new(UnixMs(0))),
        monotonic: monotonic.clone(),
    });
    agent.timings.llama_swap_restart_ms = 60_000;
    let after = |agent: &mut Agent, seconds: u64, answered: Option<bool>| {
        monotonic.advance(Duration::from_secs(seconds));
        if let Some(answered) = answered {
            let why = "a test".to_owned();
            agent.llama_swap_said(Update::Silent { answered, why });
        }
        agent.restart_silent_llama_swap(agent.now());
        agent.restarted
    };
    // An hour of refusals, then nothing: that is another matter.
    assert!(!after(&mut agent, 0, Some(true)));
    assert!(!after(&mut agent, 3600, Some(false)));
    assert!(!after(&mut agent, 30, Some(false)));
    // An answer, whatever it says, starts the time again.
    assert!(!after(&mut agent, 20, Some(true)));
    assert!(!after(&mut agent, 20, Some(false)));
    assert!(!after(&mut agent, 59, None));
    assert!(after(&mut agent, 1, None));
}
