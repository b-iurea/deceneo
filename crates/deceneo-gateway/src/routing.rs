//! The call planner: which node serves each waiting call, when to wake a
//! node, when to let a node switch model and when to interrupt a batch call.
//!
//! [`plan`] is a pure function of a snapshot of the world: no clock, no I/O,
//! no randomness, no logging. The scheduler that owns the queues rebuilds the
//! [`World`] and calls it at every event and every second, so it is called
//! over and over on almost identical worlds. That is why it is written to be
//! stable: it never proposes an action that its own earlier answer already
//! put under way, as long as the caller reflects the decisions in the next
//! world. A `Dispatch` makes the call active, a `Wake` makes the node
//! `Waking`, a `Preempt` sets `preempting` on the call, `Expire` and
//! `Unservable` remove the call. The one exception is the backup wake-up of
//! rule 6, which depends on how long the call has waited, not on what was
//! decided: a call that has already waited long enough when its first node is
//! woken gets the second at the next plan.
//!
//! # Rules
//!
//! Calls are looked at one by one, by effective priority (interactive, agent,
//! batch, system; a batch call that has waited `batch_promote_after_s` ranks
//! as agent) and then by arrival. What is decided for one call counts for the
//! next ones: slots taken, models given to idle nodes, nodes being woken,
//! preemptions. The timers of a call are those of its own class, also when
//! promotion has changed its rank.
//!
//! 1. A call that has waited `max_wait_s` expires.
//! 2. Its candidates are the nodes that list the model and are not in
//!    maintenance. With none, or when the model is unknown, the call is
//!    unservable; so it is for every class but batch when all candidates are
//!    in `Error { retry: false }`: an error now beats a useless wait.
//! 3. A usable node (`Online` and `ready`) takes a call when
//!    a. it holds the call's model (the model of its active calls, else the
//!    loaded one) and has a free slot, or
//!    b. it has no active calls and giving up its model is lawful: nobody
//!    waits for it, or the call outranks everybody who does, or the call has
//!    waited `swap_after_s`.
//! 4. The node is chosen by: a before b; within each, the node of the session,
//!    then the home node of the model, then configuration order. A
//!    conversation on a node that has since moved on to another model is no
//!    longer in memory: it is not worth a reload, and the reason logged for a
//!    swap or a load is never `session_node`.
//! 5. A call that has waited `swap_after_s` and is kept from its node by
//!    another model reserves it: the node takes no new call of equal or lower
//!    rank until it is free. Calls that come earlier in the order are not
//!    held back, and nothing is reserved when the model is already held by a
//!    usable candidate (the call waits for a slot of its own model, which a
//!    swap elsewhere would not shorten).
//! 6. A call that cannot start wakes a node (never for `system`): a candidate
//!    that is off, shutting down or in `Error { retry: true }`, home first, and
//!    never one that calls may not wake (`calls_may_wake`).
//!    That is done at once when no candidate is online or waking. Otherwise
//!    only after `wake_extra_after_s`, or when `wake_extra_queue` calls of the
//!    class are still waiting. While a candidate is waking, or was woken in
//!    this pass, a normal wake-up takes about 40 s: another node is only a
//!    backup for one that is late, when it is the only one on its way, no
//!    other candidate is online and the call has waited
//!    `max(wake_extra_after_s, wake_timeout_s / 2)`; the queue threshold does
//!    not count then. With two on their way, the call waits for them.
//! 7. An interactive call that cannot start preempts one active, preemptible
//!    batch call on a candidate, and only if that gives it a place: the node
//!    holds its model, or all that runs on it can be preempted; not on a node
//!    reserved against the call by rule 5. At most one preemption per plan,
//!    and none for a call that has a candidate where one is already under
//!    way. The place freed is the call's: while it waits for a node to be
//!    emptied, calls of a lower class do not enter that node, from the first
//!    pass on and without waiting for `swap_after_s`. The node that is kept
//!    clear and the node that is interrupted are chosen by the same function:
//!    the node that already holds the model, so that nothing is swapped out,
//!    then the node of the session, then the one with the fewest calls to
//!    interrupt, the home node and configuration order.
//!
//! Dispatches and the rules that need to know which calls are left (the queue
//! threshold of rule 6, preemption) are decided in two passes: first every
//! call that can start, then, for those that cannot, wake-ups and preemption.
//! In the first pass the calls that could not start are looked at again as
//! long as a decision has been taken meanwhile, since a node that swaps to a
//! model can take more calls for it: planning the result again changes
//! nothing. The interactive calls are settled this way before the others are
//! looked at, because the node that rule 7 empties for one of them depends on
//! where the rest of them go, and no other call may fill it meanwhile.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use deceneo_proto::{ClassPolicy, ModelId, ModelSpec, NodeId, Policy, TrafficClass, UnixMs};
use serde::{Serialize, Serializer};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
pub struct CallId(pub u64);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NodePhase {
    Off,
    Waking,
    Online,
    ShuttingDown,
    Unreachable,
    /// `retry`: the node may be tried again.
    Error {
        retry: bool,
    },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct NodeView {
    pub id: NodeId,
    pub phase: NodePhase,
    /// Why it is in `Error`: a short snake_case word.
    pub cause: Option<&'static str>,
    /// How many times in a row it has been on without ever being ready.
    pub never_ready: u32,
    /// False when a call that waits must not have it switched on, although it
    /// is off or going off: that would achieve nothing, or it is for the
    /// operator to decide.
    pub calls_may_wake: bool,
    /// It is in `Error`, and calls leave it alone until then. `None` also when
    /// there is no such time, and it is for the operator.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub held_off_until: Option<UnixMs>,
    /// llama-swap answers.
    pub ready: bool,
    pub maintenance: bool,
    /// The model llama-swap has loaded, if any.
    pub loaded: Option<ModelId>,
    /// The models the node can serve.
    pub models: BTreeSet<ModelId>,
}

/// A call in the queue.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Waiting {
    pub call: CallId,
    pub model: ModelId,
    pub class: TrafficClass,
    #[serde(rename = "waited_ms", serialize_with = "as_millis")]
    pub waited: Duration,
    /// The node that holds the conversation this call belongs to.
    pub session_node: Option<NodeId>,
}

fn as_millis<S: Serializer>(duration: &Duration, serializer: S) -> Result<S::Ok, S::Error> {
    serializer.serialize_u128(duration.as_millis())
}

/// A call being served.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Active {
    pub call: CallId,
    pub node: NodeId,
    pub model: ModelId,
    pub class: TrafficClass,
    /// It may be interrupted: it is batch, it has delivered no text to its
    /// client and it has not been interrupted too often (the planner does not
    /// count that, `max_preemptions` is for whoever builds the world).
    pub preemptible: bool,
    /// It is being interrupted.
    pub preempting: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct World {
    pub nodes: Vec<NodeView>,
    /// In order of arrival.
    pub waiting: Vec<Waiting>,
    pub active: Vec<Active>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PlanAction {
    /// Send the waiting call to the node.
    Dispatch { call: CallId, node: NodeId },
    /// Wake the node; `call` is the waiting call that makes it necessary.
    Wake { node: NodeId, call: CallId },
    /// Interrupt `call`, which is running on `node`, so that an interactive
    /// call can have its place. The call goes back to the queue.
    Preempt { call: CallId, node: NodeId },
    /// The call has waited too long.
    Expire { call: CallId },
    /// No node can serve the call.
    Unservable { call: CallId },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Decision {
    pub action: PlanAction,
    /// A short snake_case word, stable: it ends up in the call log.
    pub reason: &'static str,
}

/// Decides what to do with every waiting call of `world`. Expirations and
/// refusals come first, in order of arrival, then the rest in the order the
/// calls were examined.
pub fn plan(
    world: &World,
    models: &BTreeMap<ModelId, ModelSpec>,
    policy: &Policy,
) -> Vec<Decision> {
    let mut planner = Planner::new(world, models, policy);
    let mut calls = planner.admit(&world.waiting);

    // Priority first, then arrival: `admit` keeps arrival order and the sort
    // is stable.
    calls.sort_by_key(|call| call.rank);
    // A decision can open a place for a call looked at before it: a node that
    // swaps to the model it waits for. Those are looked at again until
    // nothing changes, so that planning once is enough. Interactive calls
    // settle first: each of them that is kept waiting names the node to empty
    // for it, and that choice moves as the others take their places. Calls of
    // a lower class are only looked at once it is final, or one of them could
    // fill a node that is about to be emptied.
    let mut stuck = calls;
    settle(&mut planner, &mut stuck, |call| {
        call.waiting.class == TrafficClass::Interactive
    });
    settle(&mut planner, &mut stuck, |_| true);
    for call in &stuck {
        planner.wake(call);
        planner.preempt(call);
    }
    planner.decisions
}

/// Starts the calls of `stuck` that `scope` selects, looking again at those
/// that could not go for as long as a decision is taken meanwhile.
fn settle<'a>(
    planner: &mut Planner<'a>,
    stuck: &mut Vec<Call<'a>>,
    scope: impl Fn(&Call<'a>) -> bool,
) {
    loop {
        let before = stuck.len();
        stuck.retain(|call| !scope(call) || !planner.start(call));
        if stuck.len() == before {
            break;
        }
    }
}

/// Effective priority: 0 is the highest.
type Rank = usize;
const RANKS: usize = 4;

fn rank(class: TrafficClass, waited: Duration, policy: &Policy) -> Rank {
    match class {
        TrafficClass::Interactive => 0,
        TrafficClass::Agent => 1,
        TrafficClass::Batch if waited >= secs(policy.batch_promote_after_s) => 1,
        TrafficClass::Batch => 2,
        TrafficClass::System => 3,
    }
}

fn class_index(class: TrafficClass) -> usize {
    match class {
        TrafficClass::Interactive => 0,
        TrafficClass::Agent => 1,
        TrafficClass::Batch => 2,
        TrafficClass::System => 3,
    }
}

pub(crate) fn class_policy(policy: &Policy, class: TrafficClass) -> &ClassPolicy {
    match class {
        TrafficClass::Interactive => &policy.interactive,
        TrafficClass::Agent => &policy.agent,
        TrafficClass::Batch => &policy.batch,
        TrafficClass::System => &policy.system,
    }
}

fn secs(seconds: u64) -> Duration {
    Duration::from_secs(seconds)
}

/// A waiting call that can be served, with what is needed to place it.
struct Call<'a> {
    waiting: &'a Waiting,
    /// Place in the queue, by arrival.
    order: usize,
    rank: Rank,
    limits: &'a ClassPolicy,
    slots: u32,
    /// Indexes in `Planner::nodes`, in configuration order.
    candidates: Vec<usize>,
}

impl Call<'_> {
    /// Calls are served by rank, then by arrival.
    fn turn(&self) -> (Rank, usize) {
        (self.rank, self.order)
    }

    fn starved(&self) -> bool {
        self.waiting.waited >= secs(self.limits.swap_after_s)
    }
}

/// A node as the plan goes on: the world plus what has been decided.
struct NodeState<'a> {
    view: &'a NodeView,
    /// What was running when the plan started.
    running: Vec<&'a Active>,
    /// Calls on the node, those decided in this plan included.
    active: u32,
    /// The model the node is busy with or has loaded: that of its active
    /// calls, which is what llama-swap is switching to, else the loaded one.
    held: Option<&'a ModelId>,
    /// Rank and place in the queue of the first call that has reserved the
    /// node: those after it, in the order calls are served, keep away.
    reserved: Option<(Rank, usize)>,
    /// Waking, or woken by this plan.
    waking: bool,
    /// A call on it is being preempted.
    preempting: bool,
}

impl<'a> NodeState<'a> {
    fn new(view: &'a NodeView, active: &'a [Active]) -> Self {
        let running: Vec<&Active> = active.iter().filter(|a| a.node == view.id).collect();
        Self {
            view,
            active: running.len() as u32,
            held: running.first().map(|a| &a.model).or(view.loaded.as_ref()),
            reserved: None,
            waking: view.phase == NodePhase::Waking,
            preempting: running.iter().any(|a| a.preempting),
            running,
        }
    }

    fn usable(&self) -> bool {
        self.view.phase == NodePhase::Online && self.view.ready
    }

    /// Can be woken: it is not up and not on its way, and calls may do it.
    fn wakeable(&self) -> bool {
        !self.waking
            && self.view.calls_may_wake
            && matches!(
                self.view.phase,
                NodePhase::Off | NodePhase::ShuttingDown | NodePhase::Error { retry: true }
            )
    }

    /// The call that loses least when interrupted: the latest, assuming
    /// numbers grow with arrival.
    fn victim(&self) -> Option<&'a Active> {
        self.running
            .iter()
            .filter(|a| a.class == TrafficClass::Batch && a.preemptible)
            .max_by_key(|a| a.call)
            .copied()
    }
}

/// How a call fits on a node.
#[derive(Clone, Copy, PartialEq, Eq)]
enum Fit {
    /// The node holds the model and has a slot.
    Warm,
    /// The idle node gives up another model.
    Swap,
    /// The idle node has nothing loaded.
    Load,
}

struct Planner<'a> {
    models: &'a BTreeMap<ModelId, ModelSpec>,
    policy: &'a Policy,
    nodes: Vec<NodeState<'a>>,
    decisions: Vec<Decision>,
    /// Calls waiting for a model and not decided yet, by rank.
    demand: BTreeMap<&'a ModelId, [usize; RANKS]>,
    /// Calls waiting and not decided yet, by class.
    queued: [usize; RANKS],
    /// A preemption has been decided.
    preempted: bool,
    /// Interactive calls that cannot start and wait for a node to be emptied
    /// by preemption: (their place in the queue, the node). Calls of a lower
    /// class stay out of those nodes, so that a place freed for them is not
    /// taken by the call that has just left.
    drains: Vec<(usize, usize)>,
}

impl<'a> Planner<'a> {
    fn new(world: &'a World, models: &'a BTreeMap<ModelId, ModelSpec>, policy: &'a Policy) -> Self {
        Self {
            models,
            policy,
            nodes: world
                .nodes
                .iter()
                .map(|view| NodeState::new(view, &world.active))
                .collect(),
            decisions: Vec::new(),
            demand: BTreeMap::new(),
            queued: [0; RANKS],
            preempted: false,
            drains: Vec::new(),
        }
    }

    fn decide(&mut self, action: PlanAction, reason: &'static str) {
        self.decisions.push(Decision { action, reason });
    }

    /// Rules 1 and 2: expires and refuses what must be, and returns the rest,
    /// in order of arrival.
    fn admit(&mut self, waiting: &'a [Waiting]) -> Vec<Call<'a>> {
        let mut calls = Vec::new();
        for (order, waiting) in waiting.iter().enumerate() {
            let call = waiting.call;
            let limits = class_policy(self.policy, waiting.class);
            if waiting.waited >= secs(limits.max_wait_s) {
                self.decide(PlanAction::Expire { call }, "max_wait_exceeded");
                continue;
            }
            let Some(spec) = self.models.get(&waiting.model) else {
                self.decide(PlanAction::Unservable { call }, "unknown_model");
                continue;
            };
            let candidates: Vec<usize> = (0..self.nodes.len())
                .filter(|&n| {
                    let view = self.nodes[n].view;
                    !view.maintenance && view.models.contains(&waiting.model)
                })
                .collect();
            if candidates.is_empty() {
                self.decide(PlanAction::Unservable { call }, "no_node_for_model");
                continue;
            }
            let failed = |&n: &usize| self.nodes[n].view.phase == NodePhase::Error { retry: false };
            if waiting.class != TrafficClass::Batch && candidates.iter().all(failed) {
                self.decide(PlanAction::Unservable { call }, "all_nodes_failed");
                continue;
            }

            let rank = rank(waiting.class, waiting.waited, self.policy);
            self.demand.entry(&waiting.model).or_default()[rank] += 1;
            self.queued[class_index(waiting.class)] += 1;
            calls.push(Call {
                waiting,
                order,
                rank,
                limits,
                slots: spec.slots,
                candidates,
            });
        }
        calls
    }

    /// Rules 3 to 5: puts the call on a node if it can go. Otherwise, if it
    /// is starved, reserves the nodes that keep it out.
    fn start(&mut self, call: &Call<'a>) -> bool {
        let best = call
            .candidates
            .iter()
            .filter_map(|&n| Some((n, self.fit(call, n)?)))
            .min_by_key(|&(n, fit)| {
                (
                    fit != Fit::Warm,
                    call.waiting.session_node.as_ref() != Some(&self.nodes[n].view.id),
                    !self.is_home(call, n),
                    n,
                )
            });
        let Some((n, fit)) = best else {
            if call.starved() {
                self.reserve(call);
            }
            self.drain_for(call);
            return false;
        };

        // A conversation that is on a node which has moved on to another model
        // is not in memory any more: the log says what happens there, a swap
        // or a load, not that the node had the session.
        let session = call.waiting.session_node.as_ref() == Some(&self.nodes[n].view.id);
        let reason = match fit {
            Fit::Warm if session => "session_node",
            Fit::Warm => "model_loaded",
            Fit::Swap => "swap_model",
            Fit::Load => "load_model",
        };
        self.drains.retain(|&(order, _)| order != call.order);
        let node = &mut self.nodes[n];
        node.active += 1;
        node.held = Some(&call.waiting.model);
        let node_id = node.view.id.clone();
        if let Some(ranks) = self.demand.get_mut(&call.waiting.model) {
            ranks[call.rank] -= 1;
        }
        self.queued[class_index(call.waiting.class)] -= 1;
        self.decide(
            PlanAction::Dispatch {
                call: call.waiting.call,
                node: node_id,
            },
            reason,
        );
        true
    }

    fn is_home(&self, call: &Call, node: usize) -> bool {
        let home = self
            .models
            .get(&call.waiting.model)
            .and_then(|m| m.home.as_ref());
        home == Some(&self.nodes[node].view.id)
    }

    /// How the call would fit on the node, if it can go there now.
    fn fit(&self, call: &Call, n: usize) -> Option<Fit> {
        let node = &self.nodes[n];
        if !node.usable() || node.reserved.is_some_and(|reserved| call.turn() > reserved) {
            return None;
        }
        if call.waiting.class != TrafficClass::Interactive
            && self.drains.iter().any(|&(_, drained)| drained == n)
        {
            return None;
        }
        if node.held == Some(&call.waiting.model) {
            return (node.active < call.slots).then_some(Fit::Warm);
        }
        if node.active > 0 || !self.may_give_up(node, call) {
            return None;
        }
        Some(if node.held.is_some() {
            Fit::Swap
        } else {
            Fit::Load
        })
    }

    /// Rule 3b: an idle node may drop the model it has for this call if
    /// nobody waits for that model, or the call outranks everyone who does,
    /// or the call has waited long enough to force it.
    fn may_give_up(&self, node: &NodeState, call: &Call) -> bool {
        let Some(held) = node.held else { return true };
        // No call for a model the node does not list could be sent to it.
        if !node.view.models.contains(held) || call.starved() {
            return true;
        }
        let best_waiting = self
            .demand
            .get(held)
            .and_then(|ranks| ranks.iter().position(|&n| n > 0));
        best_waiting.is_none_or(|best| call.rank < best)
    }

    /// Rule 5: the starved call could not go; the nodes it would take after a
    /// swap stop accepting calls that rank like it or lower.
    fn reserve(&mut self, call: &Call) {
        let held_by_a_candidate = call
            .candidates
            .iter()
            .any(|&n| self.nodes[n].usable() && self.nodes[n].held == Some(&call.waiting.model));
        if held_by_a_candidate {
            return;
        }
        for &n in &call.candidates {
            let node = &mut self.nodes[n];
            if node.usable() && node.active > 0 {
                node.reserved = Some(node.reserved.map_or(call.turn(), |r| r.min(call.turn())));
            }
        }
    }

    /// Rule 6.
    fn wake(&mut self, call: &Call) {
        let waiting = call.waiting;
        if waiting.class == TrafficClass::System {
            return;
        }
        let nodes = &self.nodes;
        let online = call
            .candidates
            .iter()
            .any(|&n| nodes[n].view.phase == NodePhase::Online);
        let waking = call
            .candidates
            .iter()
            .filter(|&&n| nodes[n].view.phase == NodePhase::Waking)
            .count();
        let woken_now = call
            .candidates
            .iter()
            .any(|&n| nodes[n].waking && nodes[n].view.phase != NodePhase::Waking);
        let reason = if !online && waking == 0 && !woken_now {
            "no_node_online"
        } else if woken_now {
            // Woken a moment ago: it is not late, and a third is not needed.
            return;
        } else if waking > 0 {
            // A normal wake-up takes a while: a second node only backs up a
            // first that is late, which a long wait shows, and only when no
            // other candidate is up to take the call. With two on their way
            // there is nothing more to do than wait for them.
            let late = call.limits.wake_extra_after_s.is_some_and(|after| {
                waiting.waited >= secs(after.max(self.policy.wake_timeout_s / 2))
            });
            if online || waking > 1 || !late {
                return;
            }
            "node_late"
        } else if call
            .limits
            .wake_extra_after_s
            .is_some_and(|after| waiting.waited >= secs(after))
        {
            "waited_long"
        } else if call
            .limits
            .wake_extra_queue
            .is_some_and(|queue| self.queued[class_index(waiting.class)] >= queue)
        {
            "queue_long"
        } else {
            return;
        };

        let target = call
            .candidates
            .iter()
            .copied()
            .filter(|&n| self.nodes[n].wakeable())
            .min_by_key(|&n| (!self.is_home(call, n), n));
        let Some(n) = target else { return };
        self.nodes[n].waking = true;
        let node = self.nodes[n].view.id.clone();
        self.decide(
            PlanAction::Wake {
                node,
                call: waiting.call,
            },
            reason,
        );
    }

    /// Rule 7: an interactive call that cannot start waits for a node to be
    /// emptied by preemption: the node where it would have a place. From now
    /// on, in this pass, calls of a lower class keep away from that node. The
    /// choice is made again each time the call is looked at, so after the last
    /// look it reflects everything that was decided in the pass.
    fn drain_for(&mut self, call: &Call) {
        self.drains.retain(|&(order, _)| order != call.order);
        if let Some(n) = self.drain_target(call) {
            self.drains.push((call.order, n));
        }
    }

    /// The node that is, or will be, emptied for the call. The same one is
    /// kept clear of lower classes and interrupted: they cannot disagree.
    fn drain_target(&self, call: &Call) -> Option<usize> {
        if call.waiting.class != TrafficClass::Interactive {
            return None;
        }
        call.candidates
            .iter()
            .copied()
            .filter(|&n| self.frees_a_place(call, n))
            .min_by_key(|&n| {
                (
                    self.nodes[n].held != Some(&call.waiting.model),
                    call.waiting.session_node.as_ref() != Some(&self.nodes[n].view.id),
                    self.nodes[n].active,
                    !self.is_home(call, n),
                    n,
                )
            })
    }

    /// Rule 7.
    fn preempt(&mut self, call: &Call) {
        if self.preempted {
            return;
        }
        let Some(&(_, n)) = self.drains.iter().find(|&&(order, _)| order == call.order) else {
            return;
        };
        // Somebody is already making room on one of its nodes: wait for it
        // rather than interrupting a second call for the same purpose.
        if call
            .candidates
            .iter()
            .any(|&c| self.nodes[c].usable() && self.nodes[c].preempting)
        {
            return;
        }
        let Some(victim) = self.nodes[n].victim() else {
            return;
        };
        self.preempted = true;
        self.nodes[n].preempting = true;
        let node = self.nodes[n].view.id.clone();
        self.decide(
            PlanAction::Preempt {
                call: victim.call,
                node,
            },
            "interactive_needs_place",
        );
    }

    /// Interrupting batch calls on the node would let the call in. Not when
    /// the node is reserved against it: it would still be kept out. On a node
    /// that holds its model, a slot is taken by a batch call that can go; on
    /// any other, everything that runs there must be able to go, since a node
    /// that is not idle does not swap, and nothing may have been decided on it
    /// in this pass.
    fn frees_a_place(&self, call: &Call, n: usize) -> bool {
        let node = &self.nodes[n];
        if !node.usable() || node.reserved.is_some_and(|reserved| call.turn() > reserved) {
            return false;
        }
        let can_go =
            |a: &&Active| a.class == TrafficClass::Batch && (a.preemptible || a.preempting);
        if node.held == Some(&call.waiting.model) {
            return node.running.iter().any(can_go);
        }
        !node.running.is_empty()
            && node.running.len() as u32 == node.active
            && node.running.iter().all(can_go)
    }
}
