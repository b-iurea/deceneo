//! The life of one node as the gateway sees it: a state machine with no I/O.
//!
//! [`NodeRuntime`] takes [`NodeEvent`]s together with the time they happened
//! and answers with [`NodeEffect`]s: send a Wake-on-LAN packet, record a phase
//! change. It never sends, sleeps or reads a clock, so a test drives it with
//! plain numbers. The [scheduler](crate::scheduler) owns one runtime per node,
//! feeds it the events of the agent link, calls it with [`NodeEvent::Tick`]
//! about once a second and carries out the effects.
//!
//! ```text
//!        WakeRequested                 AgentConnected
//!  Off ────────────────▶ Waking ─────────────────────────▶ Online
//!   ▲                      │ wake_timeout_s                  │   │
//!   │                      ▼                                 │   │ ShuttingDown
//!   │                 Error{retry:false} ─error_retry_s▶ Error{retry:true}
//!   │                                                        │   ▼
//!   ├─────────────── (agent disconnects) ──────────── ShuttingDown
//!   └─ unreachable_grace_s ── Unreachable ◀─ (agent disconnects)
//! ```
//!
//! The two ways into `Off` at the bottom lead to `Error{retry:false}` instead if
//! the node has never been ready: see *A boot that was good for nothing*.
//!
//! # Rules
//!
//! - **No dead end.** `AgentConnected` leads to `Online` from every phase,
//!   whatever the boot id. `WakeRequested` is accepted in every phase except
//!   `Online` and `Waking` (where it changes nothing): from `ShuttingDown` it
//!   is a wake while the node is still going down, from `Unreachable` and
//!   `Error` it means the operator insists. `Waking` always ends, in `Online`
//!   or in `Error`, and `Error` can be woken again at once and expires into
//!   `Error { retry: true }` by itself, unless the node has been given up:
//!   then the operator has to ask for it, or the node to come back on its own.
//! - **A boot that was good for nothing** is one that ends without llama-swap
//!   ever having answered: a wrong key, an expired certificate. The next will
//!   end in the same way, and a call that waits would have the machine switched
//!   on and off for as long as it waits. So its end leads to `Error`, with the
//!   cause `never_ready`, and not to `Off`; and after [`MAX_NEVER_READY`] in a
//!   row [`NodeView::calls_may_wake`] is false and `Error` does not expire. The
//!   count starts again when a boot is ready and when the operator wakes or
//!   resets the node. It counts boots, however they end: announced, by losing
//!   the connection for good, by the next boot. Not one whose shutdown the
//!   operator has ordered, and none twice.
//! - While such a boot is going off calls may not wake the node either: that
//!   would skip `Error`, and start the next one at once.
//! - **A wake that nobody answers** is not counted among those boots, because
//!   nothing is known of it: the machine may be without power, or it may be on
//!   with an agent that cannot connect (the certificate of the node has
//!   expired), go off by itself after a while, and be switched on again by the
//!   next wake. So the time before a call may try again, `error_retry_s`,
//!   doubles with each such wake in a row, up to [`LONGEST_RETRY_S`], and there
//!   is always a next time: a machine that was only without power comes back
//!   by itself. The count starts again when an agent connects, when the
//!   operator wakes or resets the node, and when he gives it another MAC.
//! - **A wake is repeated.** The first packet goes out with the request, then
//!   one every `wol_interval_s`, on a fixed grid: a late tick sends one
//!   packet, not a burst. A node that is still shutting down ignores packets,
//!   and the measured boot takes about 40 s, so the repeats are what wakes it.
//! - **Only a connection completes a wake.** `Inference` never changes the
//!   phase: while the node is `Waking` after a shutdown, the old agent may
//!   still talk on its open connection, and that must not count as the node
//!   being back. `AgentConnected` does, because a new connection means a new
//!   `hello`; an agent that reconnects while its node is shutting down
//!   repeats `ShuttingDown` right after, which takes the node back to
//!   `ShuttingDown`.
//! - **`ShutdownCancelled` leads to `Online` from every phase but `Online`,
//!   while the agent's connection is still open.** The event carries no boot
//!   id, but a connection that has not been closed since `AgentConnected` is
//!   the one of the boot the node is running, and a boot that cancels its
//!   shutdown is up, whatever the gateway had made of it meanwhile (a wake that
//!   timed out, an operator reset).
//! - **A wake that times out with the connection still open emits
//!   [`NodeEffect::CloseLink`].** An agent that announced a shutdown and then
//!   neither disconnected nor cancelled leaves a machine that is up, so a
//!   magic packet does nothing and no new `hello` will come. Closing the
//!   connection makes the agent connect again, and `AgentConnected` takes the
//!   node to `Online` (unless the agent repeats `ShuttingDown`, which is then
//!   true).
//! - **Leaving `Online` clears `ready` and `loaded`.** So does every
//!   `AgentConnected`: what llama-swap is doing is unknown until the agent
//!   says so. The agent therefore reports its inference state right after its
//!   `hello` and right after it cancels a shutdown; until then the node is
//!   `Online` but not `ready`, and the planner does not use it.
//! - **One `Record` per phase change**, with a short, stable cause (the words
//!   are in the tests). The `reason` text of `WakeRequested` and
//!   `ShuttingDown` is not a cause: the scheduler keeps it for its own records.
//! - **Time.** Elapsed times are counted from the instant a phase was entered.
//!   If the clock is set back, the instants kept are moved back with it, so a
//!   node never waits for a time that has passed.
//!
//! The disconnection of a *replaced* connection must not reach the runtime:
//! see [`crate::agent_link::LinkEvent`].

use std::collections::BTreeMap;
use std::time::Duration;

use deceneo_proto::{Hello, InferenceState, LoadedModel, ModelId, NodeSpec, Policy, UnixMs};
use serde::{Serialize, Serializer};

use crate::routing::{NodePhase, NodeView};

/// The cause of an `Error` that follows a boot good for nothing.
const NEVER_READY: &str = "never_ready";

/// Boots in a row that may end without having been ready before calls stop
/// waking the node.
pub const MAX_NEVER_READY: u32 = 3;

/// How far the time before a call may try again grows, in seconds, when nobody
/// answers the wakes. If `error_retry_s` is longer, it stays as it is.
pub const LONGEST_RETRY_S: u64 = 4 * 3600;

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeEvent {
    /// A call needs the node. `reason` is not used by the state machine.
    WakeRequested { reason: String },
    /// The operator asked for the node, whatever has become of it so far.
    OperatorWake,
    /// The operator has ordered the shutdown of the node (`true`), or it turns
    /// out that the order will not be carried out.
    ShutdownOrdered(bool),
    /// The agent's connection is up and has said hello.
    AgentConnected(Hello),
    /// The agent's connection is gone: closed, lost or silent for too long.
    AgentDisconnected,
    /// What llama-swap is doing, as the agent reports it.
    Inference(InferenceState),
    /// The agent announced a shutdown. `reason` is not used by the state
    /// machine.
    ShuttingDown { reason: String },
    /// The agent gave up the shutdown it announced.
    ShutdownCancelled,
    /// Time has passed: the only way timers run out.
    Tick,
    /// The operator clears a failure.
    OperatorReset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum NodeEffect {
    /// Send a magic packet to the node's MAC address.
    SendWol,
    /// Close the connection of the agent (`LinkHandle::close` of the
    /// connection that announced itself last). The link then reports the end
    /// of the connection as usual and the agent connects again.
    CloseLink,
    /// A boot has ended without ever being ready: the last of `times` in a row.
    /// At [`MAX_NEVER_READY`] calls stop waking the node.
    NeverReady { times: u32 },
    /// The node changed phase; `cause` is a short snake_case word.
    Record {
        from: NodePhase,
        to: NodePhase,
        cause: String,
    },
}

/// A node cannot take another identity: the scheduler keeps runtimes by id.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("a node cannot change its id when it is reconfigured")]
pub struct IdChanged;

/// Stable names of the phases, for logs and the database.
pub fn phase_name(phase: NodePhase) -> &'static str {
    match phase {
        NodePhase::Off => "off",
        NodePhase::Waking => "waking",
        NodePhase::Online => "online",
        NodePhase::ShuttingDown => "shutting_down",
        NodePhase::Unreachable => "unreachable",
        NodePhase::Error { retry: false } => "error",
        NodePhase::Error { retry: true } => "error_retry",
    }
}

/// Written as its stable name.
impl Serialize for NodePhase {
    fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        serializer.serialize_str(phase_name(*self))
    }
}

/// The timers of the policy that concern one node, in milliseconds.
#[derive(Debug, Clone, Copy)]
struct Timers {
    wake_timeout: i64,
    wol_interval: i64,
    unreachable_grace: i64,
    error_retry: i64,
}

/// The boot of the agent that connected last.
#[derive(Debug, Default)]
struct Boot {
    was_ready: bool,
    /// The operator has ordered its end.
    shutdown_ordered: bool,
    /// Its end has been taken into account. It may still turn out to be alive,
    /// and end again.
    settled: bool,
}

impl Boot {
    /// Nothing explains why it was never ready.
    fn is_bad(&self) -> bool {
        !self.was_ready && !self.shutdown_ordered
    }
}

#[derive(Debug)]
pub struct NodeRuntime {
    spec: NodeSpec,
    timers: Timers,
    /// llama-swap's name for a model -> the model.
    names: BTreeMap<String, ModelId>,
    phase: NodePhase,
    /// When the phase was entered.
    since: UnixMs,
    /// When the next Wake-on-LAN packet is due, while `Waking`.
    next_wol: UnixMs,
    boot_id: Option<String>,
    /// The one `boot_id` names.
    boot: Boot,
    /// Boots in a row that have ended without being ready.
    never_ready: u32,
    /// Wakes in a row that nobody has answered.
    unanswered: u32,
    /// Why the node is in `Error`.
    error_cause: &'static str,
    /// The agent's connection has not been closed since it was opened.
    link_open: bool,
    ready: bool,
    /// What the agent last reported; empty unless `Online` and `ready`.
    reported: Vec<LoadedModel>,
}

impl NodeRuntime {
    /// A node nobody has heard from: `Off`. `names` maps the names llama-swap
    /// uses to the models of the configuration.
    pub fn new(spec: NodeSpec, policy: &Policy, names: BTreeMap<String, ModelId>) -> Self {
        Self {
            spec,
            timers: timers(policy),
            names,
            phase: NodePhase::Off,
            since: UnixMs(0),
            next_wol: UnixMs(0),
            boot_id: None,
            boot: Boot::default(),
            never_ready: 0,
            unanswered: 0,
            error_cause: "",
            link_open: false,
            ready: false,
            reported: Vec::new(),
        }
    }

    /// Takes a new spec, policy and name map without losing the phase.
    pub fn reconfigure(
        &mut self,
        spec: NodeSpec,
        policy: &Policy,
        names: BTreeMap<String, ModelId>,
    ) -> Result<(), IdChanged> {
        if spec.id != self.spec.id {
            return Err(IdChanged);
        }
        if spec.mac != self.spec.mac {
            // The wakes went to another machine.
            self.unanswered = 0;
        }
        self.spec = spec;
        self.timers = timers(policy);
        self.names = names;
        Ok(())
    }

    pub fn apply(&mut self, event: NodeEvent, now: UnixMs) -> Vec<NodeEffect> {
        self.follow_clock(now);
        let mut effects = Vec::new();
        match event {
            NodeEvent::WakeRequested { .. } => self.wake_requested(now, &mut effects),
            NodeEvent::OperatorWake => {
                self.forgive();
                self.wake_requested(now, &mut effects);
            }
            NodeEvent::ShutdownOrdered(ordered) => self.boot.shutdown_ordered = ordered,
            NodeEvent::AgentConnected(hello) => self.agent_connected(hello, now, &mut effects),
            NodeEvent::AgentDisconnected => self.agent_disconnected(now, &mut effects),
            NodeEvent::Inference(state) => self.inference(state),
            NodeEvent::ShuttingDown { .. } => {
                if self.phase == NodePhase::Online {
                    self.enter(
                        NodePhase::ShuttingDown,
                        "agent_shutting_down",
                        now,
                        &mut effects,
                    );
                }
            }
            NodeEvent::ShutdownCancelled => {
                self.boot.shutdown_ordered = false;
                // The connection that announced the shutdown is still open,
                // so the boot is the same and it is up.
                if self.link_open && self.phase != NodePhase::Online {
                    self.enter(NodePhase::Online, "shutdown_cancelled", now, &mut effects);
                }
            }
            NodeEvent::Tick => self.tick(now, &mut effects),
            NodeEvent::OperatorReset => {
                self.forgive();
                if matches!(self.phase, NodePhase::Error { .. } | NodePhase::Unreachable) {
                    self.enter(NodePhase::Off, "operator_reset", now, &mut effects);
                }
            }
        }
        effects
    }

    pub fn view(&self) -> NodeView {
        NodeView {
            id: self.spec.id.clone(),
            phase: self.phase,
            cause: matches!(self.phase, NodePhase::Error { .. }).then_some(self.error_cause),
            never_ready: self.never_ready,
            calls_may_wake: self.calls_may_wake(),
            held_off_until: self.held_off_until(),
            coming_for: Duration::ZERO,
            ready: self.ready,
            maintenance: self.spec.maintenance,
            loaded: self.loaded(),
            models: self.spec.models.clone(),
        }
    }

    pub fn phase(&self) -> NodePhase {
        self.phase
    }

    /// llama-swap answers.
    pub fn is_ready(&self) -> bool {
        self.ready
    }

    /// The machine is off, whether its last boot was good for something or not.
    /// Not after a wake that nobody has answered: then nothing is known.
    pub fn is_down(&self) -> bool {
        match self.phase {
            NodePhase::Off => true,
            NodePhase::Error { .. } => self.error_cause == NEVER_READY,
            _ => false,
        }
    }

    /// The boot id of the agent that connected last; `None` before the first.
    pub fn boot_id(&self) -> Option<&str> {
        self.boot_id.as_deref()
    }

    pub fn spec(&self) -> &NodeSpec {
        &self.spec
    }

    /// The first model llama-swap reports as `ready` that is one of the
    /// configuration; one that is not does not hide the ones after it. A model
    /// that is still `starting` is not loaded yet.
    fn loaded(&self) -> Option<ModelId> {
        self.reported
            .iter()
            .filter(|model| model.state == "ready")
            .find_map(|model| self.names.get(&model.name))
            .cloned()
    }

    /// If the clock was set back, the instants kept move back with it: what
    /// was due at a time that now lies in the future would never come.
    fn follow_clock(&mut self, now: UnixMs) {
        self.since = self.since.min(now);
        self.next_wol = self
            .next_wol
            .min(UnixMs(now.0.saturating_add(self.timers.wol_interval)));
    }

    fn elapsed(&self, now: UnixMs) -> i64 {
        now.0.saturating_sub(self.since.0)
    }

    fn calls_may_wake(&self) -> bool {
        let good_for_nothing = self.phase == NodePhase::ShuttingDown && self.boot.is_bad();
        self.never_ready < MAX_NEVER_READY && !good_for_nothing
    }

    /// How long an error lasts before a call may wake the node again.
    fn retry_after(&self) -> i64 {
        let first = self.timers.error_retry;
        let doublings = self.unanswered.saturating_sub(1);
        first
            .saturating_mul(2_i64.saturating_pow(doublings))
            .min(first.max(millis(LONGEST_RETRY_S)))
    }

    /// When the time that calls must leave the node alone is over, if it is
    /// running.
    pub fn held_off_until(&self) -> Option<UnixMs> {
        let running = self.phase == NodePhase::Error { retry: false };
        (running && self.never_ready < MAX_NEVER_READY)
            .then(|| UnixMs(self.since.0.saturating_add(self.retry_after())))
    }

    /// The operator wants the node, or wants to start afresh: what it has done
    /// so far does not count, the boot that may be ending included.
    fn forgive(&mut self) {
        self.never_ready = 0;
        self.unanswered = 0;
        self.boot.settled |= self.phase != NodePhase::Online;
    }

    /// The last boot is over.
    fn settle_boot(&mut self, effects: &mut Vec<NodeEffect>) {
        if self.boot_id.is_some() && self.boot.is_bad() && !self.boot.settled {
            self.never_ready = self.never_ready.saturating_add(1);
            effects.push(NodeEffect::NeverReady {
                times: self.never_ready,
            });
        }
        self.boot.settled = true;
    }

    /// The machine is off: `Off` with `cause`, unless it has been on for
    /// nothing.
    fn machine_off(&mut self, cause: &'static str, now: UnixMs, effects: &mut Vec<NodeEffect>) {
        self.settle_boot(effects);
        // One that was given up is not taken back because its next boot, which
        // was no better, has ended by an order.
        if self.boot.is_bad() || self.never_ready >= MAX_NEVER_READY {
            let error = NodePhase::Error { retry: false };
            self.enter(error, NEVER_READY, now, effects);
        } else {
            self.enter(NodePhase::Off, cause, now, effects);
        }
    }

    /// Changes the phase and says so. Leaving `Online` forgets what was
    /// known about llama-swap.
    fn enter(
        &mut self,
        to: NodePhase,
        cause: &'static str,
        now: UnixMs,
        effects: &mut Vec<NodeEffect>,
    ) {
        let from = self.phase;
        if from == to {
            return;
        }
        if to == (NodePhase::Error { retry: false }) {
            self.error_cause = cause;
        }
        if from == NodePhase::Online {
            self.forget_inference();
        }
        self.phase = to;
        self.since = now;
        effects.push(NodeEffect::Record {
            from,
            to,
            cause: cause.to_owned(),
        });
    }

    fn forget_inference(&mut self) {
        self.ready = false;
        self.reported.clear();
    }

    fn wake_requested(&mut self, now: UnixMs, effects: &mut Vec<NodeEffect>) {
        if matches!(self.phase, NodePhase::Online | NodePhase::Waking) {
            return;
        }
        self.enter(NodePhase::Waking, "wake_requested", now, effects);
        self.next_wol = UnixMs(now.0.saturating_add(self.timers.wol_interval));
        effects.push(NodeEffect::SendWol);
    }

    fn agent_connected(&mut self, hello: Hello, now: UnixMs, effects: &mut Vec<NodeEffect>) {
        if self.boot_id.as_ref() != Some(&hello.boot_id) {
            self.settle_boot(effects);
            self.boot = Boot::default();
            self.boot_id = Some(hello.boot_id);
        }
        self.link_open = true;
        self.unanswered = 0;
        self.forget_inference();
        self.enter(NodePhase::Online, "agent_connected", now, effects);
    }

    fn agent_disconnected(&mut self, now: UnixMs, effects: &mut Vec<NodeEffect>) {
        self.link_open = false;
        match self.phase {
            NodePhase::Online => {
                self.enter(NodePhase::Unreachable, "agent_disconnected", now, effects);
            }
            NodePhase::ShuttingDown => {
                self.machine_off("shutdown_completed", now, effects);
            }
            // A wake goes on: the node is expected to be down. Nothing else
            // had a connection to lose.
            _ => {}
        }
    }

    /// Only an `Online` node has llama-swap to report on; from any other
    /// phase the message comes from a connection that is on its way out, and
    /// it must not look like the node being back. What it says of its own boot
    /// is true all the same.
    fn inference(&mut self, state: InferenceState) {
        if state.ready && self.link_open {
            self.boot.was_ready = true;
            self.never_ready = 0;
        }
        if self.phase != NodePhase::Online {
            return;
        }
        self.ready = state.ready;
        self.reported = if state.ready {
            state.models
        } else {
            Vec::new()
        };
    }

    fn tick(&mut self, now: UnixMs, effects: &mut Vec<NodeEffect>) {
        let elapsed = self.elapsed(now);
        match self.phase {
            NodePhase::Waking if elapsed >= self.timers.wake_timeout => {
                self.unanswered = self.unanswered.saturating_add(1);
                self.enter(
                    NodePhase::Error { retry: false },
                    "wake_timeout",
                    now,
                    effects,
                );
                // A connection that is still open belongs to a machine that
                // is up and will not answer a magic packet.
                if self.link_open {
                    effects.push(NodeEffect::CloseLink);
                }
            }
            NodePhase::Waking if now >= self.next_wol => {
                effects.push(NodeEffect::SendWol);
                // Stay on the grid `start + k * interval`; a late tick sends
                // one packet and skips the ones it missed.
                let interval = self.timers.wol_interval;
                let missed = now.0.saturating_sub(self.next_wol.0) / interval;
                let skip = missed.saturating_add(1).saturating_mul(interval);
                self.next_wol = UnixMs(self.next_wol.0.saturating_add(skip));
            }
            NodePhase::Error { retry: false }
                if self.held_off_until().is_some_and(|until| until <= now) =>
            {
                self.enter(
                    NodePhase::Error { retry: true },
                    "retry_allowed",
                    now,
                    effects,
                );
            }
            NodePhase::Unreachable if elapsed >= self.timers.unreachable_grace => {
                self.machine_off("connection_lost", now, effects);
            }
            _ => {}
        }
    }
}

fn timers(policy: &Policy) -> Timers {
    Timers {
        wake_timeout: millis(policy.wake_timeout_s),
        wol_interval: millis(policy.wol_interval_s).max(1),
        unreachable_grace: millis(policy.unreachable_grace_s),
        error_retry: millis(policy.error_retry_s),
    }
}

fn millis(seconds: u64) -> i64 {
    i64::try_from(seconds)
        .unwrap_or(i64::MAX)
        .saturating_mul(1000)
}
