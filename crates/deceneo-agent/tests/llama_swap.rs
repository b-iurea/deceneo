#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Following llama-swap, against the simulator.

mod support;

use std::time::Duration;

use deceneo_agent::llama_swap::{LlamaSwap, Update, follow};
use deceneo_agent::settings::Settings;
use deceneo_agent::shutdown::{PauseIf, PauseOutcome};
use deceneo_proto::{InferenceState, LoadedModel};
use deceneo_sim::{FakeLlamaSwap, FakeOptions};
use support::*;
use tokio::net::TcpListener;

const SHORT: Duration = Duration::from_millis(1);
/// A call that lasts longer than any test.
const LONG: Duration = Duration::from_secs(60);

struct Bench {
    node: FakeNode,
    sim: FakeLlamaSwap,
    settings: Settings,
}

impl Bench {
    async fn new(call: Duration) -> Self {
        let node = FakeNode::new();
        let sim = llama_swap(call).await;
        let settings = settings(&node, &sim.url());
        Self {
            node,
            sim,
            settings,
        }
    }

    /// Follows the simulator, and waits until it is known to be ready.
    async fn follow(&self) -> LlamaSwap {
        let mut llama_swap = follow(&self.settings).unwrap();
        until(&mut llama_swap, "ready", |state| state.ready).await;
        llama_swap
    }
}

async fn next(llama_swap: &mut LlamaSwap) -> Update {
    within("an update", llama_swap.updates.recv())
        .await
        .expect("the watcher is gone")
}

/// Skips updates up to a state that `wanted` accepts.
async fn until(
    llama_swap: &mut LlamaSwap,
    what: &str,
    wanted: impl Fn(&InferenceState) -> bool,
) -> InferenceState {
    within(what, async {
        loop {
            if let Update::Answering(state) = next(llama_swap).await
                && wanted(&state)
            {
                return state;
            }
        }
    })
    .await
}

/// Skips updates up to a silence.
async fn until_silent(llama_swap: &mut LlamaSwap) -> (bool, String) {
    within("silence", async {
        loop {
            if let Update::Silent { answered, why } = next(llama_swap).await {
                return (answered, why);
            }
        }
    })
    .await
}

fn nothing_new(llama_swap: &mut LlamaSwap) {
    if let Ok(update) = llama_swap.updates.try_recv() {
        panic!("{update:?}");
    }
}

#[tokio::test]
async fn reports_the_requests_and_the_model() {
    let bench = Bench::new(LONG).await;
    let mut llama_swap = follow(&bench.settings).unwrap();
    let first = until(&mut llama_swap, "ready", |state| state.ready).await;
    assert_eq!(first.models, []);
    assert_eq!(first.in_flight, 0);

    let call = Call::start(&bench.sim).await;
    let loaded = until(&mut llama_swap, "the model", |state| {
        state.models.iter().any(|model| model.state == "ready")
    })
    .await;
    assert_eq!(loaded.in_flight, 1);
    // llama-swap's own name, as it is.
    let model = LoadedModel {
        name: MODEL.to_owned(),
        state: "ready".to_owned(),
    };
    assert_eq!(loaded.models, [model]);

    drop(call);
    let over = until(&mut llama_swap, "the end", |state| state.in_flight == 0).await;
    assert_eq!(over.models.len(), 1, "the model stays loaded");
}

#[tokio::test]
async fn resumes_a_llama_swap_that_was_left_paused_as_soon_as_it_answers() {
    let bench = Bench::new(SHORT).await;
    // The pause survived the last power-off, and llama-swap starts after the
    // agent.
    follow(&bench.settings)
        .unwrap()
        .handle
        .pause(PauseIf::Always)
        .await;
    assert!(bench.sim.is_paused());
    bench.sim.set_ready(false);
    let mut llama_swap = follow(&bench.settings).unwrap();
    until_silent(&mut llama_swap).await;

    bench.sim.set_ready(true);
    until(&mut llama_swap, "ready", |state| state.ready).await;
    assert!(!bench.sim.is_paused());
}

#[tokio::test]
async fn silence_is_not_an_empty_state() {
    let bench = Bench::new(LONG).await;
    let mut llama_swap = bench.follow().await;
    let _call = Call::start(&bench.sim).await;
    until(&mut llama_swap, "the call", |state| state.in_flight == 1).await;

    bench.sim.set_ready(false);
    let (answered, why) = loop {
        match next(&mut llama_swap).await {
            Update::Silent { answered, why } => break (answered, why),
            Update::Answering(state) => assert_eq!(state.in_flight, 1, "a count made up"),
        }
    };
    assert!(!answered);
    assert!(!why.is_empty());
    assert_eq!(llama_swap.handle.check().await, None);

    bench.sim.set_ready(true);
    let back = until(&mut llama_swap, "it is back", |state| state.ready).await;
    assert_eq!(back.in_flight, 0);
}

#[tokio::test]
async fn a_wrong_key_is_a_refusal() {
    let node = FakeNode::new();
    let sim = FakeLlamaSwap::start(FakeOptions {
        models: vec![MODEL.to_owned()],
        api_key: Some("right".to_owned()),
        tokens: 1,
        ..FakeOptions::default()
    })
    .await;
    let mut settings = settings(&node, &sim.url());
    node.write("key", "wrong\n");
    settings.llama_swap_api_key_file = Some(node.dir().join("key"));
    let mut llama_swap = follow(&settings).unwrap();
    let (answered, why) = until_silent(&mut llama_swap).await;
    assert!(answered);
    assert!(why.contains("401"), "{why}");

    // The end of the line is not part of the key.
    node.write("key", "right\n");
    let mut llama_swap = follow(&settings).unwrap();
    until(&mut llama_swap, "ready", |state| state.ready).await;

    node.write("key", "\n");
    let error = follow(&settings).err().expect("an empty key").to_string();
    assert!(error.contains("no usable API key"), "{error}");
}

#[tokio::test]
async fn lost_remove_is_corrected_by_periodic_snapshot() {
    let mut bench = Bench::new(LONG).await;
    bench.settings.timings.snapshot_refresh_ms = 100;
    let mut llama_swap = bench.follow().await;
    let call = Call::start(&bench.sim).await;
    until(&mut llama_swap, "the call", |state| state.in_flight == 1).await;

    // The end of the call is never announced, and the stream stays open.
    bench.sim.set_losing_events(true);
    drop(call);
    eventually("the call to end", || bench.sim.in_flight() == 0).await;
    until(&mut llama_swap, "the count is right", |state| {
        state.in_flight == 0
    })
    .await;
}

#[tokio::test]
async fn a_check_reads_a_fresh_snapshot() {
    let bench = Bench::new(LONG).await;
    let mut llama_swap = bench.follow().await;
    bench.sim.set_losing_events(true);
    let call = Call::start(&bench.sim).await;
    assert_eq!(llama_swap.handle.check().await, Some(1));
    // And the update says so too.
    until(&mut llama_swap, "the call", |state| state.in_flight == 1).await;
    drop(call);
    eventually("the call to end", || bench.sim.in_flight() == 0).await;
    assert_eq!(llama_swap.handle.check().await, Some(0));
}

#[tokio::test]
async fn opening_the_stream_again_leaves_no_gap() {
    let mut bench = Bench::new(Duration::from_millis(300)).await;
    // As often as it can.
    bench.settings.timings.snapshot_refresh_ms = 1;
    let mut llama_swap = bench.follow().await;
    let call = Call::start(&bench.sim).await;
    let mut counts = vec![0];
    within("the call to be over", async {
        while counts != [0, 1, 0] {
            let Update::Answering(state) = next(&mut llama_swap).await else {
                panic!("silent while it was answering");
            };
            assert!(state.ready);
            if counts.last() != Some(&state.in_flight) {
                counts.push(state.in_flight);
            }
            // It never looks finished, or like two, in between.
            assert!([0, 1, 0].starts_with(&counts), "{counts:?}");
        }
    })
    .await;
    assert!(call.answer().await.starts_with("HTTP/1.1 200"));
}

#[tokio::test]
async fn pausing_stops_at_a_request_that_is_known() {
    let bench = Bench::new(LONG).await;
    let mut llama_swap = bench.follow().await;
    let call = Call::start(&bench.sim).await;
    until(&mut llama_swap, "the call", |state| state.in_flight == 1).await;
    assert_eq!(
        llama_swap.handle.pause(PauseIf::Idle).await,
        PauseOutcome::Busy(1)
    );
    assert!(!bench.sim.is_paused());
    assert_eq!(bench.sim.in_flight(), 1);

    // Without the condition it cuts it.
    assert_eq!(
        llama_swap.handle.pause(PauseIf::Always).await,
        PauseOutcome::Paused
    );
    assert!(bench.sim.is_paused());
    assert!(call.answer().await.starts_with("HTTP/1.1 502"));
}

#[tokio::test]
async fn paused_is_not_ready_until_it_is_resumed() {
    let bench = Bench::new(SHORT).await;
    let mut llama_swap = bench.follow().await;
    assert_eq!(
        llama_swap.handle.pause(PauseIf::Idle).await,
        PauseOutcome::Paused
    );
    until(&mut llama_swap, "not ready", |state| !state.ready).await;

    // The first attempt fails: it goes on by itself.
    bench.sim.set_ready(false);
    llama_swap.handle.resume().await;
    assert!(bench.sim.is_paused());
    bench.sim.set_ready(true);
    until(&mut llama_swap, "ready", |state| state.ready).await;
    assert!(!bench.sim.is_paused());
}

#[tokio::test]
async fn resuming_is_reported_before_it_is_answered() {
    let bench = Bench::new(SHORT).await;
    let mut llama_swap = bench.follow().await;
    llama_swap.handle.pause(PauseIf::Idle).await;
    llama_swap.handle.resume().await;
    // Everything is in the queue by now: the last one says ready.
    let mut last = None;
    while let Ok(update) = llama_swap.updates.try_recv() {
        last = Some(update);
    }
    let Some(Update::Answering(state)) = last else {
        panic!("{last:?}");
    };
    assert!(state.ready);
}

#[tokio::test]
async fn an_answer_that_does_not_come_is_given_up() {
    let mut bench = Bench::new(SHORT).await;
    // It takes connections and never says a word.
    let mute = TcpListener::bind("127.0.0.1:0").await.unwrap();
    bench.settings.llama_swap_url = format!("http://{}", mute.local_addr().unwrap());
    bench.settings.timings.request_timeout_ms = 30;
    bench.settings.timings.pause_timeout_ms = 30;
    let mut llama_swap = follow(&bench.settings).unwrap();
    let (answered, why) = until_silent(&mut llama_swap).await;
    assert!(!answered);
    assert!(why.contains("no answer in 30 ms"), "{why}");
    assert_eq!(within("a check", llama_swap.handle.check()).await, None);
    let pause = llama_swap.handle.pause(PauseIf::Always);
    let PauseOutcome::Failed(why) = within("a pause", pause).await else {
        panic!("paused?");
    };
    assert!(why.contains("no answer in 30 ms"), "{why}");
    drop(bench.node);
}

#[tokio::test]
async fn a_quiet_llama_swap_is_not_reported_again_and_again() {
    let mut bench = Bench::new(SHORT).await;
    bench.settings.timings.snapshot_refresh_ms = 5;
    let mut llama_swap = bench.follow().await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    nothing_new(&mut llama_swap);
}

#[tokio::test]
async fn the_old_stream_is_read_until_the_new_one_has_begun() {
    let node = FakeNode::new();
    let scripted = ScriptedLlamaSwap::start(Script::default()).await;
    let mut settings = settings(&node, &scripted.url);
    settings.timings.snapshot_refresh_ms = 200;
    let mut llama_swap = follow(&settings).unwrap();
    until(&mut llama_swap, "ready", |state| state.ready).await;

    // The new stream is asked for, and does not come.
    let opened = scripted.asked("/api/events");
    scripted.change(|script| script.events = Some(Reply::Silence));
    eventually("the new stream to be asked for", || {
        scripted.asked("/api/events") > opened
    })
    .await;
    scripted.call_arrives("7");
    let Update::Answering(state) = next(&mut llama_swap).await else {
        panic!("it was given up before its time");
    };
    assert_eq!(state.in_flight, 1);
}

#[tokio::test]
async fn a_count_whose_stream_has_ended_is_not_a_zero() {
    let node = FakeNode::new();
    let scripted = ScriptedLlamaSwap::start(Script::default()).await;
    let mut settings = settings(&node, &scripted.url);
    settings.timings.request_timeout_ms = 60_000;
    let mut llama_swap = follow(&settings).unwrap();
    until(&mut llama_swap, "ready", |state| state.ready).await;
    assert_eq!(llama_swap.handle.check().await, Some(0));

    // The stream ends, and the next one is slow to come.
    let opened = scripted.asked("/api/events");
    scripted.change(|script| script.events = Some(Reply::Silence));
    scripted.end_streams();
    eventually("the end to be noticed", || {
        scripted.asked("/api/events") > opened
    })
    .await;
    let outcome = llama_swap.handle.pause(PauseIf::Idle).await;
    assert_eq!(outcome, PauseOutcome::Unknown);
    assert_eq!(scripted.asked("/api/models/pause"), 0);
    // A node that goes off because nothing is known cannot ask for more.
    let outcome = llama_swap.handle.pause(PauseIf::NotBusy).await;
    assert_eq!(outcome, PauseOutcome::Paused);
}
