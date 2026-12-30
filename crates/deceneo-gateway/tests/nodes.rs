#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The node state machine, driven by hand with a `ManualClock`: no sleeping,
//! no sockets.

use std::collections::{BTreeMap, BTreeSet};
use std::net::{IpAddr, Ipv4Addr};
use std::time::Duration;

use deceneo_gateway::nodes::{
    IdChanged, MAX_NEVER_READY, NodeEffect, NodeEvent, NodeRuntime, phase_name,
};
use deceneo_gateway::routing::NodePhase;
use deceneo_proto::{
    Clock, Hello, InferenceState, LoadedModel, MacAddr, ManualClock, ModelId, NodeId, NodeSpec,
    PROTOCOL_VERSION, Policy, UnixMs,
};
use proptest::collection::vec;
use proptest::prelude::*;

const ERROR: NodePhase = NodePhase::Error { retry: false };
const ERROR_RETRY: NodePhase = NodePhase::Error { retry: true };

fn node_id(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn model_id(id: &str) -> ModelId {
    ModelId::new(id).unwrap()
}

fn spec() -> NodeSpec {
    NodeSpec {
        id: node_id("node-a"),
        mac: MacAddr([0x02, 0x00, 0x00, 0x00, 0x00, 0x0a]),
        address: IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)),
        llama_swap_url: "http://192.0.2.10:8080".to_owned(),
        models: BTreeSet::from([model_id("model-a"), model_id("model-b")]),
        maintenance: false,
    }
}

/// llama-swap's names, which are not model ids.
fn names() -> BTreeMap<String, ModelId> {
    BTreeMap::from([
        ("org/Model-A:Q4".to_owned(), model_id("model-a")),
        ("org/Model-B:Q8".to_owned(), model_id("model-b")),
    ])
}

fn hello(boot_id: &str) -> Hello {
    Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id: node_id("node-a"),
        boot_id: boot_id.to_owned(),
        agent_version: "0.1.0".to_owned(),
        hostname: "node-a".to_owned(),
    }
}

fn inference(ready: bool, models: &[(&str, &str)]) -> NodeEvent {
    NodeEvent::Inference(InferenceState {
        ready,
        models: models
            .iter()
            .map(|(name, state)| LoadedModel {
                name: (*name).to_owned(),
                state: (*state).to_owned(),
            })
            .collect(),
        in_flight: 0,
    })
}

fn wake() -> NodeEvent {
    NodeEvent::WakeRequested {
        reason: "call waiting".to_owned(),
    }
}

fn shutting_down() -> NodeEvent {
    NodeEvent::ShuttingDown {
        reason: "idle".to_owned(),
    }
}

fn record(from: NodePhase, to: NodePhase, cause: &str) -> NodeEffect {
    NodeEffect::Record {
        from,
        to,
        cause: cause.to_owned(),
    }
}

/// A runtime and the clock that drives it.
struct Harness {
    node: NodeRuntime,
    clock: ManualClock,
    /// What the link of the agent is doing, as the events said so: the world
    /// the runtime does not see.
    link_open: bool,
}

impl Harness {
    fn new() -> Self {
        Self {
            node: NodeRuntime::new(spec(), &Policy::default(), names()),
            clock: ManualClock::new(UnixMs(1_700_000_000_000)),
            link_open: false,
        }
    }

    fn apply(&mut self, event: NodeEvent) -> Vec<NodeEffect> {
        match event {
            NodeEvent::AgentConnected(_) => self.link_open = true,
            NodeEvent::AgentDisconnected => self.link_open = false,
            _ => {}
        }
        self.node.apply(event, self.clock.now())
    }

    fn tick(&mut self) -> Vec<NodeEffect> {
        self.apply(NodeEvent::Tick)
    }

    fn advance_ms(&mut self, millis: u64) {
        self.clock.advance(Duration::from_millis(millis));
    }

    fn advance(&mut self, seconds: u64) {
        self.clock.advance(Duration::from_secs(seconds));
    }

    /// Time passes and the clock ticks.
    fn tick_after(&mut self, seconds: u64) -> Vec<NodeEffect> {
        self.advance(seconds);
        self.tick()
    }

    fn phase(&self) -> NodePhase {
        self.node.phase()
    }

    /// An agent connects and reports `model-a` ready.
    fn online(mut self) -> Self {
        self.apply(NodeEvent::AgentConnected(hello("boot-1")));
        self.apply(inference(true, &[("org/Model-A:Q4", "ready")]));
        assert_eq!(self.phase(), NodePhase::Online);
        self
    }

    /// Online, then the agent announces its shutdown.
    fn shutting_down(mut self) -> Self {
        self = self.online();
        self.apply(shutting_down());
        assert_eq!(self.phase(), NodePhase::ShuttingDown);
        self
    }

    /// Off, then woken: the wake started now.
    fn waking(mut self) -> Self {
        self.apply(wake());
        assert_eq!(self.phase(), NodePhase::Waking);
        self
    }

    /// Waking until the wake gave up.
    fn failed(mut self) -> Self {
        self = self.waking();
        self.advance(180);
        self.tick();
        assert_eq!(self.phase(), ERROR);
        self
    }

    /// The agent announced a shutdown, the node was asked for, nothing came:
    /// the wake gave up and the old connection is still open.
    fn failed_with_the_link_open(mut self) -> Self {
        self = self.shutting_down();
        self.apply(wake());
        self.advance(180);
        self.tick();
        assert_eq!(self.phase(), ERROR);
        assert!(self.link_open);
        self
    }

    /// `phase` with the agent's connection still open.
    fn link_open_in(phase: NodePhase) -> Self {
        let mut harness = Self::new();
        match phase {
            NodePhase::ShuttingDown => harness = harness.shutting_down(),
            NodePhase::Waking => {
                harness = harness.shutting_down();
                harness.apply(wake());
            }
            NodePhase::Error { retry: false } => harness = harness.failed_with_the_link_open(),
            NodePhase::Error { retry: true } => {
                harness = harness.failed_with_the_link_open();
                harness.advance(900);
                harness.tick();
            }
            NodePhase::Off => {
                harness = harness.failed_with_the_link_open();
                harness.apply(NodeEvent::OperatorReset);
            }
            NodePhase::Online | NodePhase::Unreachable => {
                unreachable!("not a phase with a link that is open and not trusted")
            }
        }
        assert_eq!(harness.phase(), phase);
        assert!(harness.link_open);
        harness
    }

    fn unreachable(mut self) -> Self {
        self = self.online();
        self.apply(NodeEvent::AgentDisconnected);
        assert_eq!(self.phase(), NodePhase::Unreachable);
        self
    }

    fn in_phase(phase: NodePhase) -> Self {
        let harness = Self::new();
        match phase {
            NodePhase::Off => harness,
            NodePhase::Waking => harness.waking(),
            NodePhase::Online => harness.online(),
            NodePhase::ShuttingDown => harness.shutting_down(),
            NodePhase::Unreachable => harness.unreachable(),
            NodePhase::Error { retry: false } => harness.failed(),
            NodePhase::Error { retry: true } => {
                let mut harness = harness.failed();
                harness.advance(900);
                harness.tick();
                assert_eq!(harness.phase(), ERROR_RETRY);
                harness
            }
        }
    }
}

const ALL_PHASES: [NodePhase; 7] = [
    NodePhase::Off,
    NodePhase::Waking,
    NodePhase::Online,
    NodePhase::ShuttingDown,
    NodePhase::Unreachable,
    ERROR,
    ERROR_RETRY,
];

#[test]
fn a_new_node_is_off_and_unknown() {
    let harness = Harness::new();
    let view = harness.node.view();
    assert_eq!(view.id, node_id("node-a"));
    assert_eq!(view.phase, NodePhase::Off);
    assert!(!view.ready);
    assert!(!view.maintenance);
    assert_eq!(view.loaded, None);
    assert_eq!(view.models, spec().models);
    assert_eq!(harness.node.boot_id(), None);
}

#[test]
fn wake_repeats_every_interval() {
    let mut harness = Harness::new();
    assert_eq!(
        harness.apply(wake()),
        [
            record(NodePhase::Off, NodePhase::Waking, "wake_requested"),
            NodeEffect::SendWol
        ]
    );

    assert_eq!(harness.tick_after(5), []);
    harness.advance_ms(4_999);
    assert_eq!(harness.tick(), [], "9.999 s: not yet");
    harness.advance_ms(1);
    assert_eq!(harness.tick(), [NodeEffect::SendWol], "10 s");
    assert_eq!(harness.tick(), [], "the same instant: once");
    assert_eq!(harness.tick_after(9), []);
    assert_eq!(harness.tick_after(1), [NodeEffect::SendWol], "20 s");
    assert_eq!(harness.phase(), NodePhase::Waking);
}

#[test]
fn a_late_tick_sends_one_packet_and_keeps_the_grid() {
    let mut harness = Harness::new().waking();
    // The scheduler was stuck for 95 s: one packet, not nine.
    assert_eq!(harness.tick_after(95), [NodeEffect::SendWol]);
    assert_eq!(harness.tick(), []);
    // The grid is 10, 20, ..., so the next packet is due at 100 s.
    assert_eq!(harness.tick_after(4), []);
    assert_eq!(harness.tick_after(1), [NodeEffect::SendWol]);
}

#[test]
fn wake_times_out_to_error() {
    let mut harness = Harness::new().waking();
    harness.advance(170);
    assert_eq!(
        harness.tick(),
        [NodeEffect::SendWol],
        "still trying at 170 s"
    );
    harness.advance_ms(9_999);
    assert_eq!(harness.tick(), [], "179.999 s");

    // At 180 s a packet is due too: the timeout wins and nothing is sent.
    harness.advance_ms(1);
    assert_eq!(
        harness.tick(),
        [record(NodePhase::Waking, ERROR, "wake_timeout")]
    );
    assert_eq!(harness.tick_after(60), [], "no more packets");
    assert!(!harness.node.view().ready);
}

#[test]
fn error_retry_after_900s() {
    let mut harness = Harness::new().failed();
    harness.advance_ms(899_999);
    assert_eq!(harness.tick(), [], "899.999 s after the failure");
    assert_eq!(harness.phase(), ERROR);
    harness.advance_ms(1);
    assert_eq!(
        harness.tick(),
        [record(ERROR, ERROR_RETRY, "retry_allowed")]
    );
    assert_eq!(
        harness.tick_after(3600),
        [],
        "nothing more happens by itself"
    );

    // The next call tries again.
    assert_eq!(
        harness.apply(wake()),
        [
            record(ERROR_RETRY, NodePhase::Waking, "wake_requested"),
            NodeEffect::SendWol
        ]
    );
}

#[test]
fn an_error_can_be_woken_before_it_expires() {
    // The operator insists.
    let mut harness = Harness::in_phase(ERROR);
    assert_eq!(
        harness.apply(wake()),
        [
            record(ERROR, NodePhase::Waking, "wake_requested"),
            NodeEffect::SendWol
        ]
    );
    // And the new wake has its own 180 s.
    harness.advance(170);
    assert_eq!(harness.tick(), [NodeEffect::SendWol]);
    harness.advance(10);
    assert_eq!(
        harness.tick(),
        [record(NodePhase::Waking, ERROR, "wake_timeout")]
    );
}

#[test]
fn connected_goes_online_from_any_phase() {
    for phase in ALL_PHASES {
        let mut harness = Harness::in_phase(phase);
        let effects = harness.apply(NodeEvent::AgentConnected(hello("boot-9")));
        assert_eq!(harness.phase(), NodePhase::Online, "from {phase:?}");
        assert_eq!(harness.node.boot_id(), Some("boot-9"));
        if phase == NodePhase::Online {
            assert_eq!(effects, [], "no phase change, nothing to record");
        } else {
            assert_eq!(
                effects,
                [record(phase, NodePhase::Online, "agent_connected")],
                "from {phase:?}"
            );
        }
        // Nothing is known about llama-swap until the agent reports it.
        let view = harness.node.view();
        assert!(!view.ready, "from {phase:?}");
        assert_eq!(view.loaded, None, "from {phase:?}");
    }
}

#[test]
fn gateway_restart_sees_running_node() {
    let mut harness = Harness::new();
    assert_eq!(harness.phase(), NodePhase::Off);
    let effects = harness.apply(NodeEvent::AgentConnected(hello("boot-7")));
    assert_eq!(
        effects,
        [record(NodePhase::Off, NodePhase::Online, "agent_connected")],
        "a node that was already up is not woken"
    );
    assert_eq!(harness.node.boot_id(), Some("boot-7"));
}

#[test]
fn shutting_down_then_wake_keeps_sending_wol() {
    let mut harness = Harness::new().shutting_down();
    let old_boot = harness.node.boot_id().map(str::to_owned);
    assert_eq!(old_boot.as_deref(), Some("boot-1"));

    // A call arrives while the node is going down.
    assert_eq!(
        harness.apply(wake()),
        [
            record(NodePhase::ShuttingDown, NodePhase::Waking, "wake_requested"),
            NodeEffect::SendWol
        ]
    );
    assert_eq!(harness.tick_after(10), [NodeEffect::SendWol]);
    // The node finishes shutting down, which does not end the wake.
    assert_eq!(harness.apply(NodeEvent::AgentDisconnected), []);
    assert_eq!(harness.phase(), NodePhase::Waking);
    assert_eq!(harness.tick_after(10), [NodeEffect::SendWol]);
    assert_eq!(harness.tick_after(10), [NodeEffect::SendWol]);

    // It comes back with a new boot.
    assert_eq!(
        harness.apply(NodeEvent::AgentConnected(hello("boot-2"))),
        [record(
            NodePhase::Waking,
            NodePhase::Online,
            "agent_connected"
        )]
    );
    assert_eq!(harness.node.boot_id(), Some("boot-2"));
    assert_eq!(harness.tick_after(60), [], "no more packets once online");
}

#[test]
fn shutdown_cancelled_returns_online() {
    // From ShuttingDown.
    let mut harness = Harness::new().shutting_down();
    assert_eq!(
        harness.apply(NodeEvent::ShutdownCancelled),
        [record(
            NodePhase::ShuttingDown,
            NodePhase::Online,
            "shutdown_cancelled"
        )]
    );
    assert_eq!(harness.node.boot_id(), Some("boot-1"));
    let view = harness.node.view();
    assert!(!view.ready, "the agent has to report again");

    // From Waking, while the agent that announced the shutdown is still there.
    let mut harness = Harness::new().shutting_down();
    harness.apply(wake());
    assert_eq!(
        harness.apply(NodeEvent::ShutdownCancelled),
        [record(
            NodePhase::Waking,
            NodePhase::Online,
            "shutdown_cancelled"
        )]
    );
    assert_eq!(harness.node.boot_id(), Some("boot-1"));
    assert_eq!(harness.tick_after(60), [], "the wake is over");
}

#[test]
fn shutdown_cancelled_returns_online_from_every_phase_while_the_link_is_open() {
    // The agent that cancels is on the connection that is still open, so the
    // machine is up, whatever the gateway had decided about it.
    for phase in [
        NodePhase::ShuttingDown,
        NodePhase::Waking,
        ERROR,
        ERROR_RETRY,
        NodePhase::Off,
    ] {
        let mut harness = Harness::link_open_in(phase);
        assert_eq!(
            harness.apply(NodeEvent::ShutdownCancelled),
            [record(phase, NodePhase::Online, "shutdown_cancelled")],
            "{phase:?}"
        );
        assert_eq!(harness.node.boot_id(), Some("boot-1"));
        assert!(!harness.node.view().ready, "the agent has to report again");
        assert_eq!(
            harness.tick_after(3600),
            [],
            "{phase:?}: nothing is left to do"
        );
    }
}

#[test]
fn a_wake_that_times_out_with_the_link_open_closes_it() {
    // The agent announced a shutdown and then neither disconnected nor
    // cancelled: the machine is up, a magic packet does nothing, and no new
    // connection will come on its own.
    let mut harness = Harness::new().shutting_down();
    harness.apply(wake());
    harness.advance(180);
    assert_eq!(
        harness.tick(),
        [
            record(NodePhase::Waking, ERROR, "wake_timeout"),
            NodeEffect::CloseLink
        ]
    );
    // The link reports the end of the connection; the agent reconnects and
    // says hello: the node is back.
    assert_eq!(harness.apply(NodeEvent::AgentDisconnected), []);
    assert_eq!(harness.phase(), ERROR);
    assert_eq!(
        harness.apply(NodeEvent::AgentConnected(hello("boot-1"))),
        [record(ERROR, NodePhase::Online, "agent_connected")]
    );

    // The same from a node that was reset to Off with the connection open.
    let mut harness = Harness::link_open_in(NodePhase::Off);
    harness.apply(wake());
    assert_eq!(
        harness.tick_after(180)[..],
        [
            record(NodePhase::Waking, ERROR, "wake_timeout"),
            NodeEffect::CloseLink
        ]
    );
}

#[test]
fn a_wake_that_times_out_with_no_connection_has_no_link_to_close() {
    let mut harness = Harness::new().waking();
    harness.advance(180);
    assert_eq!(
        harness.tick(),
        [record(NodePhase::Waking, ERROR, "wake_timeout")]
    );
    // Nor one whose connection ended on its own meanwhile.
    let mut harness = Harness::new().shutting_down();
    harness.apply(wake());
    harness.apply(NodeEvent::AgentDisconnected);
    harness.advance(180);
    assert_eq!(
        harness.tick(),
        [record(NodePhase::Waking, ERROR, "wake_timeout")]
    );
}

#[test]
fn shutdown_cancelled_is_ignored_when_that_agent_is_gone() {
    // The connection closed: whoever speaks now is not that agent.
    let mut harness = Harness::new().shutting_down();
    harness.apply(wake());
    harness.apply(NodeEvent::AgentDisconnected);
    assert_eq!(harness.apply(NodeEvent::ShutdownCancelled), []);
    assert_eq!(harness.phase(), NodePhase::Waking);

    // Waking from off: there is no agent at all.
    let mut harness = Harness::new().waking();
    assert_eq!(harness.apply(NodeEvent::ShutdownCancelled), []);
    assert_eq!(harness.phase(), NodePhase::Waking);

    for phase in [
        NodePhase::Off,
        NodePhase::Online,
        NodePhase::Unreachable,
        ERROR,
        ERROR_RETRY,
    ] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(harness.apply(NodeEvent::ShutdownCancelled), []);
        assert_eq!(harness.phase(), phase);
    }
}

#[test]
fn messages_from_old_boot_do_not_complete_wake() {
    let mut harness = Harness::new().shutting_down();
    harness.apply(wake());

    // The agent that announced its shutdown is still connected and keeps
    // talking: that is not the node coming back.
    let effects = harness.apply(inference(true, &[("org/Model-A:Q4", "ready")]));
    assert_eq!(effects, []);
    assert_eq!(harness.apply(shutting_down()), []);
    assert_eq!(harness.phase(), NodePhase::Waking);
    let view = harness.node.view();
    assert!(!view.ready);
    assert_eq!(view.loaded, None);
    // The wake goes on.
    assert_eq!(harness.tick_after(10), [NodeEffect::SendWol]);

    // Only a new connection ends it.
    harness.apply(NodeEvent::AgentConnected(hello("boot-2")));
    assert_eq!(harness.phase(), NodePhase::Online);
}

#[test]
fn an_agent_that_reconnects_while_shutting_down_shuts_down_again() {
    let mut harness = Harness::new().shutting_down();
    harness.apply(wake());
    // The link blipped: same boot, new connection, then the agent repeats its
    // announcement.
    harness.apply(NodeEvent::AgentConnected(hello("boot-1")));
    assert_eq!(harness.phase(), NodePhase::Online);
    assert_eq!(harness.tick_after(60), [], "no packets while it is online");
    assert_eq!(
        harness.apply(shutting_down()),
        [record(
            NodePhase::Online,
            NodePhase::ShuttingDown,
            "agent_shutting_down"
        )]
    );
}

#[test]
fn disconnect_after_shutting_down_is_off() {
    let mut harness = Harness::new().shutting_down();
    assert_eq!(
        harness.apply(NodeEvent::AgentDisconnected),
        [record(
            NodePhase::ShuttingDown,
            NodePhase::Off,
            "shutdown_completed"
        )]
    );
    assert_eq!(harness.tick_after(3600), [], "off stays off");
}

#[test]
fn lost_node_becomes_off_after_grace() {
    let mut harness = Harness::new().online();
    assert_eq!(
        harness.apply(NodeEvent::AgentDisconnected),
        [record(
            NodePhase::Online,
            NodePhase::Unreachable,
            "agent_disconnected"
        )]
    );
    let view = harness.node.view();
    assert!(!view.ready);
    assert_eq!(view.loaded, None);

    harness.advance_ms(119_999);
    assert_eq!(harness.tick(), [], "119.999 s");
    assert_eq!(harness.phase(), NodePhase::Unreachable);
    harness.advance_ms(1);
    assert_eq!(
        harness.tick(),
        [record(
            NodePhase::Unreachable,
            NodePhase::Off,
            "connection_lost"
        )]
    );
}

#[test]
fn an_unreachable_node_that_comes_back_is_online() {
    let mut harness = Harness::new().unreachable();
    harness.advance(60);
    harness.apply(NodeEvent::AgentConnected(hello("boot-1")));
    assert_eq!(harness.phase(), NodePhase::Online);
    assert_eq!(harness.tick_after(3600), [], "the grace no longer runs");
    assert_eq!(harness.phase(), NodePhase::Online);
}

#[test]
fn an_unreachable_node_can_be_woken() {
    // The operator insists: the machine may have been switched off hard.
    let mut harness = Harness::new().unreachable();
    assert_eq!(
        harness.apply(wake()),
        [
            record(NodePhase::Unreachable, NodePhase::Waking, "wake_requested"),
            NodeEffect::SendWol
        ]
    );
}

#[test]
fn disconnect_while_waking_changes_nothing() {
    let mut harness = Harness::new().waking();
    assert_eq!(harness.apply(NodeEvent::AgentDisconnected), []);
    assert_eq!(harness.phase(), NodePhase::Waking);
    for phase in [NodePhase::Off, NodePhase::Unreachable, ERROR, ERROR_RETRY] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(harness.apply(NodeEvent::AgentDisconnected), []);
        assert_eq!(harness.phase(), phase);
    }
}

#[test]
fn wake_does_nothing_when_online_or_waking() {
    for phase in [NodePhase::Online, NodePhase::Waking] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(harness.apply(wake()), [], "{phase:?}");
        assert_eq!(harness.phase(), phase);
    }
    // And a wake that is under way keeps its own schedule.
    let mut harness = Harness::new().waking();
    harness.advance(5);
    assert_eq!(harness.apply(wake()), []);
    assert_eq!(
        harness.tick_after(5),
        [NodeEffect::SendWol],
        "10 s from the start"
    );
}

#[test]
fn wake_is_accepted_everywhere_else() {
    for phase in [
        NodePhase::Off,
        NodePhase::ShuttingDown,
        NodePhase::Unreachable,
        ERROR,
        ERROR_RETRY,
    ] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(
            harness.apply(wake()),
            [
                record(phase, NodePhase::Waking, "wake_requested"),
                NodeEffect::SendWol
            ],
            "from {phase:?}"
        );
    }
}

#[test]
fn inference_ready_sets_loaded_model() {
    let mut harness = Harness::new();
    harness.apply(NodeEvent::AgentConnected(hello("boot-1")));
    assert!(!harness.node.view().ready);

    // llama-swap answers, nothing loaded.
    assert_eq!(harness.apply(inference(true, &[])), []);
    let view = harness.node.view();
    assert!(view.ready);
    assert_eq!(view.loaded, None);

    // A model of the configuration is loaded: its name is llama-swap's.
    harness.apply(inference(true, &[("org/Model-B:Q8", "ready")]));
    assert_eq!(harness.node.view().loaded, Some(model_id("model-b")));

    // Still loading is not loaded.
    harness.apply(inference(true, &[("org/Model-A:Q4", "starting")]));
    let view = harness.node.view();
    assert!(view.ready);
    assert_eq!(view.loaded, None);

    // A model that is not in the configuration is not invented.
    harness.apply(inference(true, &[("someone/Else:Q2", "ready")]));
    let view = harness.node.view();
    assert!(view.ready);
    assert_eq!(view.loaded, None);

    // One that is not in the configuration does not hide one that is, even
    // when llama-swap lists it first.
    harness.apply(inference(
        true,
        &[
            ("someone/Else:Q2", "ready"),
            ("org/Model-B:Q8", "starting"),
            ("org/Model-A:Q4", "ready"),
        ],
    ));
    assert_eq!(harness.node.view().loaded, Some(model_id("model-a")));

    // llama-swap stops answering: whatever it listed is stale.
    harness.apply(inference(true, &[("org/Model-A:Q4", "ready")]));
    assert_eq!(harness.node.view().loaded, Some(model_id("model-a")));
    harness.apply(inference(false, &[("org/Model-A:Q4", "ready")]));
    let view = harness.node.view();
    assert!(!view.ready);
    assert_eq!(view.loaded, None);
    assert_eq!(harness.phase(), NodePhase::Online);
}

#[test]
fn leaving_online_clears_ready_and_loaded() {
    type Leave = (&'static str, fn(&mut Harness));
    let leave: [Leave; 3] = [
        ("disconnect", |h| {
            h.apply(NodeEvent::AgentDisconnected);
        }),
        ("shutdown announced", |h| {
            h.apply(shutting_down());
        }),
        ("shutdown, then disconnect", |h| {
            h.apply(shutting_down());
            h.apply(NodeEvent::AgentDisconnected);
        }),
    ];
    for (name, step) in leave {
        let mut harness = Harness::new().online();
        let view = harness.node.view();
        assert!(view.ready);
        assert_eq!(view.loaded, Some(model_id("model-a")));
        step(&mut harness);
        let view = harness.node.view();
        assert!(!view.ready, "{name}");
        assert_eq!(view.loaded, None, "{name}");
    }
}

#[test]
fn inference_outside_online_is_ignored() {
    for phase in [
        NodePhase::Off,
        NodePhase::Waking,
        NodePhase::ShuttingDown,
        NodePhase::Unreachable,
        ERROR,
        ERROR_RETRY,
    ] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(
            harness.apply(inference(true, &[("org/Model-A:Q4", "ready")])),
            []
        );
        let view = harness.node.view();
        assert_eq!(view.phase, phase);
        assert!(!view.ready, "{phase:?}");
        assert_eq!(view.loaded, None, "{phase:?}");
    }
}

#[test]
fn operator_reset_clears_a_failure() {
    for phase in [ERROR, ERROR_RETRY, NodePhase::Unreachable] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(
            harness.apply(NodeEvent::OperatorReset),
            [record(phase, NodePhase::Off, "operator_reset")],
            "from {phase:?}"
        );
        assert_eq!(harness.tick_after(3600), []);
        // Off again, so the next call wakes it at once.
        assert_eq!(
            harness.apply(wake()),
            [
                record(NodePhase::Off, NodePhase::Waking, "wake_requested"),
                NodeEffect::SendWol
            ]
        );
    }
    // Nothing else is touched: a reset is not a way to drop a working node.
    for phase in [
        NodePhase::Off,
        NodePhase::Waking,
        NodePhase::Online,
        NodePhase::ShuttingDown,
    ] {
        let mut harness = Harness::in_phase(phase);
        assert_eq!(harness.apply(NodeEvent::OperatorReset), [], "{phase:?}");
        assert_eq!(harness.phase(), phase);
    }
}

// Boots that are good for nothing.

const UP_FOR_NOTHING: &str = "never_ready";

/// How a boot can end, and what the gateway hears of it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    /// The agent says so, then its connection closes.
    Announced,
    /// The connection closes, and nobody comes back in time.
    Lost,
    /// The next one connects at once.
    Rebooted,
}

impl Harness {
    fn boot(&mut self, boot: u32, ready: bool) {
        let hello = hello(&format!("boot-{boot}"));
        self.apply(NodeEvent::AgentConnected(hello));
        self.apply(inference(false, &[]));
        if ready {
            self.apply(inference(true, &[]));
        }
    }

    /// The boot ends; the effects of the moment in which it does.
    fn end(&mut self, end: End) -> Vec<NodeEffect> {
        if end == End::Announced {
            self.apply(shutting_down());
        }
        let effects = self.apply(NodeEvent::AgentDisconnected);
        match end {
            End::Announced => effects,
            End::Lost => self.tick_after(120),
            End::Rebooted => self.apply(NodeEvent::AgentConnected(hello("boot-next"))),
        }
    }

    /// As many boots that are never ready, one after the other.
    fn good_for_nothing(times: u32) -> Self {
        let mut harness = Self::new();
        for boot in 1..=times {
            harness.apply(wake());
            harness.boot(boot, false);
            harness.end(End::Announced);
            assert_eq!(harness.phase(), ERROR);
            harness.tick_after(900);
        }
        harness
    }

    fn times(&self) -> u32 {
        self.node.view().never_ready
    }
}

#[test]
fn a_boot_that_was_never_ready_ends_in_error() {
    for (end, from) in [
        (End::Announced, NodePhase::ShuttingDown),
        (End::Lost, NodePhase::Unreachable),
    ] {
        let mut harness = Harness::new();
        harness.boot(1, false);
        assert_eq!(
            harness.end(end),
            [
                NodeEffect::NeverReady { times: 1 },
                record(from, ERROR, UP_FOR_NOTHING)
            ],
            "{end:?}"
        );
        let view = harness.node.view();
        assert_eq!((view.cause, view.never_ready), (Some(UP_FOR_NOTHING), 1));
        // The usual wait of a node in error, and it may be tried again.
        assert_eq!(harness.tick_after(899), []);
        assert_eq!(
            harness.tick_after(1),
            [record(ERROR, ERROR_RETRY, "retry_allowed")]
        );
        assert!(harness.node.view().calls_may_wake);
        assert_eq!(harness.node.view().cause, Some(UP_FOR_NOTHING));

        // One that was, for a moment, is another matter.
        let mut harness = Harness::new();
        harness.boot(1, true);
        harness.apply(inference(false, &[]));
        harness.end(end);
        assert_eq!((harness.phase(), harness.times()), (NodePhase::Off, 0));
        assert_eq!(harness.node.view().cause, None);
    }
}

#[test]
fn the_next_boot_ends_the_one_before() {
    let mut harness = Harness::new();
    harness.boot(1, false);
    let ended = harness.end(End::Rebooted);
    assert!(ended.contains(&NodeEffect::NeverReady { times: 1 }));
    assert_eq!(harness.phase(), NodePhase::Online);
    // The agent alone starting again is no new boot.
    harness.apply(NodeEvent::AgentConnected(hello("boot-next")));
    assert_eq!(harness.times(), 1);
    harness.apply(inference(true, &[]));
    assert_eq!(harness.times(), 0);
}

#[test]
fn after_three_boots_for_nothing_only_the_operator_wakes_the_node() {
    let harness = || Harness::good_for_nothing(3);
    let mut given_up = harness();
    let view = given_up.node.view();
    assert_eq!((view.phase, view.never_ready), (ERROR, 3));
    assert!(!view.calls_may_wake);
    assert_eq!(given_up.tick_after(86_400), [], "it does not expire");

    // The operator starts afresh.
    assert_eq!(
        given_up.apply(NodeEvent::OperatorWake),
        [
            record(ERROR, NodePhase::Waking, "wake_requested"),
            NodeEffect::SendWol
        ]
    );
    assert_eq!(given_up.times(), 0);
    given_up.boot(4, false);
    given_up.end(End::Announced);
    assert_eq!((given_up.phase(), given_up.times()), (ERROR, 1));
    assert!(given_up.node.view().calls_may_wake);

    let mut given_up = harness();
    given_up.apply(NodeEvent::OperatorReset);
    let view = given_up.node.view();
    assert_eq!((view.phase, view.never_ready), (NodePhase::Off, 0));
    assert!(view.calls_may_wake);

    // It comes back by itself, or somebody has pressed the button.
    let mut given_up = harness();
    given_up.boot(4, false);
    assert_eq!(given_up.phase(), NodePhase::Online);
    assert_eq!(given_up.times(), 3);
    given_up.apply(inference(true, &[]));
    assert_eq!(given_up.times(), 0);
    given_up.end(End::Announced);
    assert_eq!(given_up.phase(), NodePhase::Off);

    // And if that boot is no better, nothing has changed.
    let mut given_up = harness();
    given_up.boot(4, false);
    given_up.end(End::Announced);
    assert_eq!(given_up.phase(), ERROR);
    assert_eq!(given_up.tick_after(86_400), []);
}

#[test]
fn a_node_ready_at_the_third_attempt_is_as_good_as_new() {
    let mut harness = Harness::good_for_nothing(2);
    harness.apply(wake());
    harness.boot(3, true);
    assert_eq!(harness.times(), 0);
    assert_eq!(
        harness.end(End::Announced),
        [record(
            NodePhase::ShuttingDown,
            NodePhase::Off,
            "shutdown_completed"
        )]
    );
    // It has all its attempts again.
    for (boot, times) in [(4, 1), (5, 2)] {
        harness.apply(wake());
        harness.boot(boot, false);
        harness.end(End::Announced);
        assert_eq!(harness.times(), times);
        assert!(harness.node.view().calls_may_wake);
    }
}

#[test]
fn a_shutdown_the_operator_has_ordered_does_not_count() {
    let mut harness = Harness::good_for_nothing(2);
    harness.boot(3, false);
    harness.apply(NodeEvent::ShutdownOrdered(true));
    harness.apply(shutting_down());
    // Its connection blinks: the order stands.
    harness.apply(NodeEvent::AgentConnected(hello("boot-3")));
    harness.apply(shutting_down());
    assert!(harness.node.view().calls_may_wake);
    assert_eq!(
        harness.apply(NodeEvent::AgentDisconnected),
        [record(
            NodePhase::ShuttingDown,
            NodePhase::Off,
            "shutdown_completed"
        )]
    );
    // It says nothing for or against the node.
    assert_eq!(harness.times(), 2);

    // One that was not carried out changes nothing.
    for given_up in [
        NodeEvent::ShutdownOrdered(false),
        NodeEvent::ShutdownCancelled,
    ] {
        let mut harness = Harness::new();
        harness.boot(1, false);
        harness.apply(NodeEvent::ShutdownOrdered(true));
        harness.apply(shutting_down());
        harness.apply(given_up);
        harness.apply(shutting_down());
        harness.apply(NodeEvent::AgentDisconnected);
        assert_eq!((harness.phase(), harness.times()), (ERROR, 1));
    }

    // Nor does it take back a node that was given up.
    let mut harness = Harness::good_for_nothing(3);
    harness.boot(4, false);
    harness.apply(NodeEvent::ShutdownOrdered(true));
    harness.end(End::Announced);
    assert_eq!((harness.phase(), harness.times()), (ERROR, 3));
    assert!(!harness.node.view().calls_may_wake);
}

/// The first call would have it start again before it has gone off, and it
/// would never be seen to have failed.
#[test]
fn calls_may_not_wake_a_node_that_goes_off_without_having_been_ready() {
    let mut harness = Harness::new();
    harness.boot(1, false);
    assert!(harness.node.view().calls_may_wake);
    harness.apply(shutting_down());
    assert!(!harness.node.view().calls_may_wake);

    // The operator may, and what happens to that boot does not count.
    harness.apply(NodeEvent::OperatorWake);
    assert_eq!(harness.phase(), NodePhase::Waking);
    harness.apply(NodeEvent::AgentDisconnected);
    assert_eq!(harness.phase(), NodePhase::Waking);
    harness.boot(2, true);
    assert_eq!((harness.phase(), harness.times()), (NodePhase::Online, 0));

    // One that was ready is woken as ever.
    harness.apply(shutting_down());
    assert!(harness.node.view().calls_may_wake);
}

/// Its llama-swap answers at last, too late to stay on: the boot was good for
/// something, and the next one may come at once.
#[test]
fn a_node_ready_while_it_goes_off_was_not_on_for_nothing() {
    let mut harness = Harness::good_for_nothing(2);
    harness.apply(wake());
    harness.boot(3, false);
    harness.apply(shutting_down());
    harness.apply(inference(true, &[]));
    assert_eq!(harness.phase(), NodePhase::ShuttingDown);
    assert_eq!(harness.times(), 0);
    assert!(harness.node.view().calls_may_wake);
    assert_eq!(
        harness.apply(NodeEvent::AgentDisconnected),
        [record(
            NodePhase::ShuttingDown,
            NodePhase::Off,
            "shutdown_completed"
        )]
    );
}

/// Whoever wants the node up asks again when it is down, and only then.
#[test]
fn a_machine_is_down_when_its_boot_has_ended_not_when_nobody_has_answered() {
    assert!(Harness::good_for_nothing(1).node.is_down());
    for phase in ALL_PHASES {
        let down = Harness::in_phase(phase).node.is_down();
        assert_eq!(down, phase == NodePhase::Off, "{phase:?}");
    }
}

/// The connection is lost for longer than the grace, and it was the network.
#[test]
fn a_boot_is_counted_once() {
    let mut harness = Harness::new();
    harness.boot(1, false);
    harness.end(End::Lost);
    harness.boot(1, false);
    assert_eq!((harness.phase(), harness.times()), (NodePhase::Online, 1));
    harness.end(End::Announced);
    assert_eq!((harness.phase(), harness.times()), (ERROR, 1));
    harness.boot(2, false);
    assert_eq!(harness.times(), 1);
}

#[test]
fn a_wake_that_nobody_answers_is_no_boot() {
    let mut harness = Harness::good_for_nothing(2);
    for wait in [900, 1800, 3600, 7200, 14_400] {
        harness.unanswered();
        assert_eq!(harness.node.view().cause, Some("wake_timeout"));
        harness.tick_after(wait);
        assert_eq!((harness.phase(), harness.times()), (ERROR_RETRY, 2));
    }
}

// Wakes that nobody answers.

impl Harness {
    /// A call wakes the node, and no agent connects.
    fn unanswered(&mut self) {
        self.apply(wake());
        assert_eq!(
            self.tick_after(180),
            [record(NodePhase::Waking, ERROR, "wake_timeout")]
        );
    }

    /// Calls may not wake the node before `seconds` have passed, and may then.
    fn may_be_woken_after(&mut self, seconds: u64) {
        assert_eq!(self.tick_after(seconds - 1), [], "before {seconds} s");
        assert_eq!(
            self.tick_after(1),
            [record(ERROR, ERROR_RETRY, "retry_allowed")],
            "after {seconds} s"
        );
    }
}

/// The machine may be on each time, with an agent that cannot connect. Or it is
/// without power: so there is always a next time.
#[test]
fn each_wake_that_nobody_answers_doubles_the_wait_up_to_four_hours() {
    let mut harness = Harness::new();
    let longest = std::iter::repeat_n(14_400, 100);
    for wait in [900, 1800, 3600, 7200].into_iter().chain(longest) {
        harness.unanswered();
        harness.may_be_woken_after(wait);
    }

    // A policy that waits longer than that from the first time goes on doing so,
    // and one that does not wait never does.
    let with = |error_retry_s| {
        let mut harness = Harness::new();
        let policy = Policy {
            error_retry_s,
            ..Policy::default()
        };
        harness.node.reconfigure(spec(), &policy, names()).unwrap();
        harness
    };
    let (mut patient, mut hasty) = (with(20_000), with(0));
    for _ in 0..3 {
        patient.unanswered();
        patient.may_be_woken_after(20_000);
        hasty.unanswered();
        hasty.tick();
        assert_eq!(hasty.phase(), ERROR_RETRY);
    }
}

#[test]
fn the_wait_is_short_again_when_the_agent_connects_or_the_operator_steps_in() {
    let tried = || {
        let mut harness = Harness::new();
        for _ in 0..6 {
            harness.unanswered();
            harness.tick_after(14_400);
        }
        harness
    };

    // Of the agent it is enough that it connects: a boot that is good for
    // nothing has a rule of its own.
    let mut harness = tried();
    harness.boot(1, false);
    harness.end(End::Announced);
    assert_eq!((harness.phase(), harness.times()), (ERROR, 1));
    harness.may_be_woken_after(900);
    harness.unanswered();
    harness.may_be_woken_after(900);
    harness.unanswered();
    harness.may_be_woken_after(1800);

    // The operator's own wake is the first of the new count.
    let mut harness = tried();
    harness.apply(NodeEvent::OperatorWake);
    harness.tick_after(180);
    harness.may_be_woken_after(900);

    let mut harness = tried();
    harness.apply(NodeEvent::OperatorReset);
    harness.unanswered();
    harness.may_be_woken_after(900);
}

/// The agent of the node has a certificate that has expired: the machine goes on
/// and the gateway never hears of it.
#[test]
fn a_call_that_waits_half_a_day_wakes_a_silent_node_six_times() {
    let mut harness = Harness::new();
    let mut wakes = 0;
    for _ in 0..12 * 3600 {
        if matches!(harness.phase(), NodePhase::Off | ERROR_RETRY) {
            harness.apply(wake());
            wakes += 1;
        }
        harness.tick_after(1);
    }
    assert_eq!(wakes, 6);
}

/// The packets went to a machine that is not there.
#[test]
fn the_wait_is_short_again_when_the_mac_is_corrected() {
    let mut harness = Harness::new();
    for wait in [900, 1800, 3600] {
        harness.unanswered();
        harness.may_be_woken_after(wait);
    }
    harness.unanswered();
    assert_eq!(harness.tick_after(1000), []);
    // Nothing else in the settings of the node has to do with it.
    let mut changed = spec();
    changed.maintenance = true;
    let reconfigure = |harness: &mut Harness, spec: &NodeSpec| {
        let policy = Policy::default();
        harness.node.reconfigure(spec.clone(), &policy, names())
    };
    reconfigure(&mut harness, &changed).unwrap();
    assert_eq!(harness.tick(), []);
    changed.mac = MacAddr([0x02, 0x00, 0x00, 0x00, 0x00, 0x0b]);
    reconfigure(&mut harness, &changed).unwrap();
    // The 900 s of a first wake have passed.
    assert_eq!(
        harness.tick(),
        [record(ERROR, ERROR_RETRY, "retry_allowed")]
    );
    harness.unanswered();
    harness.may_be_woken_after(900);
}

#[test]
fn a_node_that_calls_leave_alone_says_until_when() {
    let until = |harness: &Harness| harness.node.view().held_off_until;
    let in_seconds = |harness: &Harness, seconds: i64| {
        let now = harness.clock.now();
        Some(UnixMs(now.0 + seconds * 1000))
    };
    let mut harness = Harness::new();
    for wait in [900, 1800] {
        harness.unanswered();
        let time = in_seconds(&harness, wait);
        assert_eq!(until(&harness), time);
        harness.tick_after(100);
        assert_eq!(until(&harness), time, "it does not move");
        harness.tick_after(u64::try_from(wait).unwrap() - 100);
        assert_eq!((harness.phase(), until(&harness)), (ERROR_RETRY, None));
    }

    // It holds for a boot that was good for nothing too. After the third there
    // is no such time: it is for the operator.
    let mut harness = Harness::new();
    harness.boot(1, false);
    harness.end(End::Announced);
    assert_eq!(harness.phase(), ERROR);
    assert_eq!(until(&harness), in_seconds(&harness, 900));
    let harness = Harness::good_for_nothing(3);
    assert_eq!((harness.phase(), until(&harness)), (ERROR, None));

    for phase in ALL_PHASES {
        let harness = Harness::in_phase(phase);
        assert_eq!(until(&harness).is_some(), phase == ERROR, "{phase:?}");
        // Where there is none, whoever reads the JSON finds nothing.
        let view = serde_json::to_value(harness.node.view()).unwrap();
        assert_eq!(view.get("held_off_until").is_some(), phase == ERROR);
    }
}

#[test]
fn reconfigure_keeps_the_phase_and_applies_the_new_settings() {
    let mut harness = Harness::new().online();
    let mut new_spec = spec();
    new_spec.maintenance = true;
    new_spec.models = BTreeSet::from([model_id("model-a"), model_id("model-c")]);
    let mut new_names = names();
    // llama-swap's name for model-a changed in the configuration.
    new_names.remove("org/Model-A:Q4");
    new_names.insert("org/Model-A:Q6".to_owned(), model_id("model-a"));
    harness.apply(inference(true, &[("org/Model-A:Q6", "ready")]));
    assert_eq!(
        harness.node.view().loaded,
        None,
        "unknown under the old names"
    );

    harness
        .node
        .reconfigure(new_spec.clone(), &Policy::default(), new_names)
        .unwrap();
    let view = harness.node.view();
    assert_eq!(view.phase, NodePhase::Online);
    assert!(view.ready, "what the agent reported is kept");
    assert!(view.maintenance);
    assert_eq!(view.models, new_spec.models);
    assert_eq!(
        view.loaded,
        Some(model_id("model-a")),
        "the report is read with the new names"
    );
    assert_eq!(harness.node.boot_id(), Some("boot-1"));
}

#[test]
fn reconfigure_changes_the_timers_of_a_wake_under_way() {
    let mut harness = Harness::new().waking();
    harness.advance(5);
    let policy = Policy {
        wake_timeout_s: 30,
        wol_interval_s: 2,
        ..Policy::default()
    };
    harness.node.reconfigure(spec(), &policy, names()).unwrap();
    assert_eq!(harness.phase(), NodePhase::Waking);
    // 25 s into a 30 s wake.
    assert_eq!(harness.tick_after(20), [NodeEffect::SendWol]);
    assert_eq!(
        harness.tick_after(5),
        [record(NodePhase::Waking, ERROR, "wake_timeout")]
    );
}

#[test]
fn reconfigure_refuses_another_node() {
    let mut harness = Harness::new().online();
    let mut other = spec();
    other.id = node_id("node-b");
    assert_eq!(
        harness.node.reconfigure(other, &Policy::default(), names()),
        Err(IdChanged)
    );
    assert_eq!(harness.node.view().id, node_id("node-a"));
    assert_eq!(harness.node.spec().id, node_id("node-a"));
}

#[test]
fn a_clock_set_back_does_not_stall_a_wake() {
    let mut harness = Harness::new().waking();
    harness.advance(100);
    harness.tick();
    // The clock is set back an hour (a time sync).
    harness.clock.set(UnixMs(1_700_000_000_000 - 3_600_000));
    assert_eq!(harness.tick(), [], "nothing is due yet");
    // From here on the schedule runs again from the new time.
    assert_eq!(harness.tick_after(10), [NodeEffect::SendWol]);
    assert_eq!(harness.tick_after(10), [NodeEffect::SendWol]);
    harness.advance(160);
    assert_eq!(
        harness.tick(),
        [record(NodePhase::Waking, ERROR, "wake_timeout")]
    );
}

#[test]
fn phase_names_are_stable() {
    let names: Vec<&str> = ALL_PHASES.iter().map(|phase| phase_name(*phase)).collect();
    assert_eq!(
        names,
        [
            "off",
            "waking",
            "online",
            "shutting_down",
            "unreachable",
            "error",
            "error_retry"
        ]
    );
}

// What must hold after any history, not only the ones above.

#[derive(Debug, Clone)]
enum Step {
    Wake,
    OperatorWake,
    ShutdownOrdered(bool),
    Connect(u8),
    Disconnect,
    Inference(bool),
    ShuttingDown,
    ShutdownCancelled,
    Tick,
    Reset,
    Pass(u32),
}

fn step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(Step::Wake),
        1 => Just(Step::OperatorWake),
        1 => any::<bool>().prop_map(Step::ShutdownOrdered),
        3 => (0u8..3).prop_map(Step::Connect),
        3 => Just(Step::Disconnect),
        2 => any::<bool>().prop_map(Step::Inference),
        2 => Just(Step::ShuttingDown),
        2 => Just(Step::ShutdownCancelled),
        4 => Just(Step::Tick),
        1 => Just(Step::Reset),
        4 => (0u32..400_000).prop_map(Step::Pass),
    ]
}

fn run(harness: &mut Harness, step: &Step) {
    let event = match step {
        Step::Wake => wake(),
        Step::OperatorWake => NodeEvent::OperatorWake,
        Step::ShutdownOrdered(ordered) => NodeEvent::ShutdownOrdered(*ordered),
        Step::Connect(boot) => NodeEvent::AgentConnected(hello(&format!("boot-{boot}"))),
        Step::Disconnect => NodeEvent::AgentDisconnected,
        Step::Inference(ready) => inference(*ready, &[("org/Model-A:Q4", "ready")]),
        Step::ShuttingDown => shutting_down(),
        Step::ShutdownCancelled => NodeEvent::ShutdownCancelled,
        Step::Tick => NodeEvent::Tick,
        Step::Reset => NodeEvent::OperatorReset,
        Step::Pass(millis) => {
            harness.advance_ms(u64::from(*millis));
            return;
        }
    };
    let before = harness.phase();
    let effects = harness.apply(event);
    // Every phase change is recorded, and only those.
    let after = harness.phase();
    let recorded: Vec<&NodeEffect> = effects
        .iter()
        .filter(|effect| matches!(effect, NodeEffect::Record { .. }))
        .collect();
    if before == after {
        assert!(recorded.is_empty(), "{effects:?}");
    } else {
        assert_eq!(recorded.len(), 1, "{effects:?}");
        assert!(matches!(
            recorded[0],
            NodeEffect::Record { from, to, cause } if *from == before && *to == after && !cause.is_empty()
        ));
    }
    let view = harness.node.view();
    if after != NodePhase::Online {
        assert!(!view.ready && view.loaded.is_none(), "{after:?}");
    }
    // One that calls may not wake never looks as if they could.
    let failed = matches!(after, NodePhase::Error { .. });
    assert_eq!(view.cause.is_some(), failed, "{after:?}");
    if view.never_ready >= MAX_NEVER_READY {
        assert!(!view.calls_may_wake);
        assert_ne!(after, NodePhase::Off);
    } else if after != NodePhase::ShuttingDown {
        assert!(view.calls_may_wake, "{after:?}");
    }
}

/// Plays the world described at `no_history_leaves_a_dead_end` for ten
/// minutes and says whether the node is Online by then.
fn comes_back(harness: &mut Harness) -> bool {
    // When the live agent connects again, if its connection is closed.
    let mut reconnect_at: Option<u64> = (!harness.link_open).then_some(5);
    for second in 0..600u64 {
        if harness.phase() == NodePhase::Online {
            return true;
        }
        harness.advance(1);
        let mut events = vec![NodeEvent::Tick];
        // A call that keeps waiting asks for the node every ten seconds.
        if second % 10 == 0 {
            events.push(wake());
        }
        if reconnect_at == Some(second) {
            reconnect_at = None;
            events.push(NodeEvent::AgentConnected(hello("boot-live")));
        }
        while !events.is_empty() {
            let event = events.remove(0);
            for effect in harness.apply(event) {
                if effect == NodeEffect::CloseLink {
                    // The link closes the connection and says so.
                    events.push(NodeEvent::AgentDisconnected);
                    reconnect_at = Some(second + 5);
                }
            }
        }
    }
    harness.phase() == NodePhase::Online
}

/// What a machine whose llama-swap never answers can go through while calls
/// wait for it: no operator, and nothing that is ready.
fn hopeless_step() -> impl Strategy<Value = Step> {
    prop_oneof![
        3 => Just(Step::Wake),
        3 => Just(Step::Connect(0)),
        3 => Just(Step::Disconnect),
        3 => Just(Step::ShuttingDown),
        1 => Just(Step::ShutdownCancelled),
        1 => Just(Step::Inference(false)),
        2 => Just(Step::Tick),
        3 => (0u32..1_200_000).prop_map(Step::Pass),
    ]
}

proptest! {
    /// Calls that go on asking, for days and in any order of events, start such
    /// a machine three times and no more. The machine: it is on or off, starts
    /// only when it is off and a packet arrives, and has a new boot id then.
    #[test]
    fn calls_start_a_hopeless_machine_three_times_at_most(
        steps in vec(hopeless_step(), 0..400),
    ) {
        let mut harness = Harness::new();
        let (mut on, mut boots) = (false, 0u32);
        for step in &steps {
            let event = match step {
                // As the planner does.
                Step::Wake => {
                    let view = harness.node.view();
                    let down = matches!(
                        view.phase,
                        NodePhase::Off | NodePhase::ShuttingDown | ERROR_RETRY
                    );
                    if !(down && view.calls_may_wake) {
                        continue;
                    }
                    wake()
                }
                Step::Connect(_) if on => {
                    NodeEvent::AgentConnected(hello(&format!("boot-{boots}")))
                }
                Step::Connect(_) => continue,
                Step::Disconnect => {
                    // The end of a shutdown, or the connection alone.
                    on &= harness.phase() != NodePhase::ShuttingDown;
                    NodeEvent::AgentDisconnected
                }
                Step::ShuttingDown if on && harness.link_open => shutting_down(),
                Step::ShutdownCancelled if on && harness.link_open => NodeEvent::ShutdownCancelled,
                Step::Inference(_) if harness.link_open => inference(false, &[]),
                Step::Pass(millis) => {
                    harness.advance_ms(u64::from(*millis));
                    NodeEvent::Tick
                }
                _ => NodeEvent::Tick,
            };
            if harness.apply(event).contains(&NodeEffect::SendWol) && !on {
                on = true;
                boots += 1;
            }
        }
        prop_assert!(boots <= MAX_NEVER_READY, "{boots} boots");
        prop_assert!(harness.times() <= boots);
    }

    /// An agent that connects always finds the way in, after any history.
    #[test]
    fn a_connecting_agent_always_gets_online(steps in vec(step(), 0..40)) {
        let mut harness = Harness::new();
        for step in &steps {
            run(&mut harness, step);
        }
        harness.apply(NodeEvent::AgentConnected(hello("boot-new")));
        prop_assert_eq!(harness.phase(), NodePhase::Online);
    }

    /// With a live machine and its agent behind the link, a node comes back
    /// to Online after any history, however it got where it is, as long as
    /// something keeps asking for it. The world: the machine is up, so a
    /// magic packet does nothing; an agent whose connection is closed (by
    /// itself or by the gateway's `CloseLink`) connects again after a few
    /// seconds; one whose connection is open says nothing new.
    #[test]
    fn no_history_leaves_a_dead_end(steps in vec(step(), 0..40)) {
        let mut harness = Harness::new();
        for step in &steps {
            run(&mut harness, step);
        }
        prop_assert!(
            comes_back(&mut harness),
            "still {:?} after ten minutes of asking, link open: {}",
            harness.phase(),
            harness.link_open
        );
    }

    /// After any history, a day without news and a request for the node: it
    /// is up or on its way, and a wake under way keeps sending packets.
    #[test]
    fn a_wake_is_accepted_and_repeated_after_any_history(steps in vec(step(), 0..40)) {
        let mut harness = Harness::new();
        for step in &steps {
            run(&mut harness, step);
        }
        harness.advance(86_400);
        harness.tick();
        harness.apply(wake());
        prop_assert!(
            matches!(harness.phase(), NodePhase::Waking | NodePhase::Online),
            "{:?}",
            harness.phase()
        );
        if harness.phase() == NodePhase::Waking {
            let effects = harness.tick_after(10);
            prop_assert!(effects.contains(&NodeEffect::SendWol), "{effects:?}");
        }
    }
}
