#![allow(clippy::unwrap_used, clippy::expect_used)]

//! One scenario per rule of the planner. The properties that must hold on any
//! world are in `routing_properties.rs`.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use TrafficClass::{Agent, Batch, Interactive, System};
use deceneo_gateway::routing::{
    Active, CallId, Decision, NodePhase, NodeView, PlanAction, Waiting, World, plan,
};
use deceneo_proto::{ModelId, ModelSpec, NodeId, Policy, TrafficClass};

fn node_id(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

fn model_id(id: &str) -> ModelId {
    ModelId::new(id).unwrap()
}

fn dispatch(call: u64, node: &str) -> PlanAction {
    PlanAction::Dispatch {
        call: CallId(call),
        node: node_id(node),
    }
}

fn wake(node: &str, call: u64) -> PlanAction {
    PlanAction::Wake {
        node: node_id(node),
        call: CallId(call),
    }
}

/// For interactive call 1, the only one that waits in most scenarios.
fn preempt(call: u64, node: &str) -> PlanAction {
    preempt_for(1, call, node)
}

fn preempt_for(place_for: u64, call: u64, node: &str) -> PlanAction {
    PlanAction::Preempt {
        call: CallId(call),
        node: node_id(node),
        place_for: CallId(place_for),
    }
}

fn expire(call: u64) -> PlanAction {
    PlanAction::Expire { call: CallId(call) }
}

fn unservable(call: u64) -> PlanAction {
    PlanAction::Unservable { call: CallId(call) }
}

/// A node under construction: ready when online, serving nothing yet.
struct Node(NodeView);

fn node(id: &str, phase: NodePhase) -> Node {
    Node(NodeView {
        id: node_id(id),
        phase,
        cause: None,
        never_ready: 0,
        calls_may_wake: true,
        held_off_until: None,
        coming_for: Duration::ZERO,
        ready: phase == NodePhase::Online,
        maintenance: false,
        loaded: None,
        models: BTreeSet::new(),
    })
}

fn online(id: &str) -> Node {
    node(id, NodePhase::Online)
}

fn off(id: &str) -> Node {
    node(id, NodePhase::Off)
}

impl Node {
    fn serves(mut self, models: &[&str]) -> Self {
        self.0.models = models.iter().map(|m| model_id(m)).collect();
        self
    }

    fn loaded(mut self, model: &str) -> Self {
        self.0.loaded = Some(model_id(model));
        self
    }

    fn coming_for(mut self, seconds: u64) -> Self {
        self.0.coming_for = Duration::from_secs(seconds);
        self
    }

    fn not_ready(mut self) -> Self {
        self.0.ready = false;
        self
    }

    fn maintenance(mut self) -> Self {
        self.0.maintenance = true;
        self
    }
}

/// A world, the models and the policy, built one fact at a time. Models are
/// registered with one slot as soon as a node serves them.
struct Scenario {
    nodes: Vec<NodeView>,
    models: BTreeMap<ModelId, ModelSpec>,
    waiting: Vec<Waiting>,
    active: Vec<Active>,
    policy: Policy,
}

impl Scenario {
    fn new() -> Self {
        Self {
            nodes: Vec::new(),
            models: BTreeMap::new(),
            waiting: Vec::new(),
            active: Vec::new(),
            policy: Policy::default(),
        }
    }

    fn node(mut self, node: Node) -> Self {
        for model in &node.0.models {
            self.models
                .entry(model.clone())
                .or_insert_with(|| ModelSpec {
                    id: model.clone(),
                    upstream: None,
                    slots: 1,
                    home: None,
                });
        }
        self.nodes.push(node.0);
        self
    }

    fn slots(mut self, model: &str, slots: u32) -> Self {
        self.models.get_mut(&model_id(model)).unwrap().slots = slots;
        self
    }

    fn home(mut self, model: &str, node: &str) -> Self {
        self.models.get_mut(&model_id(model)).unwrap().home = Some(node_id(node));
        self
    }

    /// Calls are listed in arrival order.
    fn waiting(mut self, call: u64, model: &str, class: TrafficClass, waited_s: u64) -> Self {
        self.waiting.push(Waiting {
            call: CallId(call),
            model: model_id(model),
            class,
            waited: Duration::from_secs(waited_s),
            session_node: None,
        });
        self
    }

    /// The last waiting call belongs to a conversation held by `node`.
    fn session(mut self, node: &str) -> Self {
        self.waiting.last_mut().unwrap().session_node = Some(node_id(node));
        self
    }

    /// A call being served. Batch calls can be preempted unless told otherwise.
    fn running(mut self, call: u64, node: &str, model: &str, class: TrafficClass) -> Self {
        self.active.push(Active {
            call: CallId(call),
            node: node_id(node),
            model: model_id(model),
            class,
            preemptible: class == Batch,
            preempting: false,
            preempted_for: None,
        });
        self
    }

    /// The last running call has already delivered text to its client.
    fn not_preemptible(mut self) -> Self {
        self.active.last_mut().unwrap().preemptible = false;
        self
    }

    /// The last running call is being interrupted, for a call that has gone.
    fn preempting(mut self) -> Self {
        self.active.last_mut().unwrap().preempting = true;
        self
    }

    /// The last running call is being interrupted for `call`.
    fn preempting_for(mut self, call: u64) -> Self {
        self.active.last_mut().unwrap().preempted_for = Some(CallId(call));
        self.preempting()
    }

    fn world(&self) -> World {
        World {
            nodes: self.nodes.clone(),
            waiting: self.waiting.clone(),
            active: self.active.clone(),
        }
    }

    fn decisions(&self) -> Vec<Decision> {
        plan(&self.world(), &self.models, &self.policy)
    }

    fn actions(&self) -> Vec<PlanAction> {
        self.decisions().into_iter().map(|d| d.action).collect()
    }

    fn reasons(&self) -> Vec<&'static str> {
        self.decisions().into_iter().map(|d| d.reason).collect()
    }

    /// Plans once per second for `seconds` seconds, doing what the scheduler
    /// does with the answer: a dispatched call runs, a preempted one leaves at
    /// the end of the second and queues again, the others wait. Returns the
    /// actions of each second.
    fn run(mut self, seconds: usize) -> Vec<Vec<PlanAction>> {
        let mut steps = Vec::new();
        for _ in 0..seconds {
            let actions = self.actions();
            for action in &actions {
                match action {
                    PlanAction::Dispatch { call, node } => {
                        let at = self.waiting.iter().position(|w| w.call == *call).unwrap();
                        let w = self.waiting.remove(at);
                        let view = self.nodes.iter_mut().find(|n| &n.id == node).unwrap();
                        view.loaded = Some(w.model.clone());
                        self.active.push(Active {
                            call: w.call,
                            node: node.clone(),
                            model: w.model,
                            class: w.class,
                            preemptible: w.class == Batch,
                            preempting: false,
                            preempted_for: None,
                        });
                    }
                    PlanAction::Preempt {
                        call, place_for, ..
                    } => {
                        let active = self.active.iter_mut().find(|a| a.call == *call).unwrap();
                        active.preempting = true;
                        active.preempted_for = Some(*place_for);
                    }
                    other => panic!("not part of this scenario: {other:?}"),
                }
            }
            for w in &mut self.waiting {
                w.waited += Duration::from_secs(1);
            }
            let (leaving, staying) = self.active.drain(..).partition(|a| a.preempting);
            self.active = staying;
            let leaving: Vec<Active> = leaving;
            for a in leaving {
                self.waiting.insert(
                    0,
                    Waiting {
                        call: a.call,
                        model: a.model,
                        class: a.class,
                        waited: Duration::ZERO,
                        session_node: None,
                    },
                );
            }
            steps.push(actions);
        }
        steps
    }
}

/// `count` batch calls for `model`, numbered from `first`, none of them close
/// to any threshold.
fn queue(scenario: Scenario, first: u64, count: u64, model: &str, class: TrafficClass) -> Scenario {
    (first..first + count).fold(scenario, |s, call| s.waiting(call, model, class, 0))
}

// ---------------------------------------------------------------- waking

#[test]
fn off_node_is_woken_for_interactive() {
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [wake("a", 1)]);
}

#[test]
fn system_never_wakes() {
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]))
        .waiting(1, "m1", System, 0)
        .waiting(2, "m1", System, 100);
    assert_eq!(s.actions(), []);
}

#[test]
fn system_is_served_when_node_is_up() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]))
        .waiting(1, "m1", System, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);
}

#[test]
fn agent_and_batch_wake_too() {
    for class in [Agent, Batch] {
        let s = Scenario::new()
            .node(off("a").serves(&["m1"]))
            .waiting(1, "m1", class, 0);
        assert_eq!(s.actions(), [wake("a", 1)], "{class:?}");
    }
}

#[test]
fn online_but_not_ready_waits() {
    // The node is up and llama-swap is about to answer: neither a call nor
    // another wake-up is useful yet.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).not_ready())
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), []);

    // Not even when another node could be woken and the call has waited for
    // long: a has just come up, and will be ready in a moment. It is another
    // matter if it has been so for as long as a call waits before a second node
    // is woken.
    let up_for = |seconds, class, waited| {
        Scenario::new()
            .node(online("a").serves(&["m1"]).not_ready().coming_for(seconds))
            .node(off("b").serves(&["m1"]))
            .waiting(1, "m1", class, waited)
    };
    assert_eq!(up_for(0, Interactive, 200).actions(), []);
    assert_eq!(up_for(19, Interactive, 200).actions(), []);
    assert_eq!(up_for(20, Interactive, 19).actions(), []);
    assert_eq!(up_for(20, Interactive, 20).actions(), [wake("b", 1)]);
    assert_eq!(up_for(20, Interactive, 20).reasons(), ["waited_long"]);
    assert_eq!(up_for(59, Agent, 200).actions(), []);
    assert_eq!(up_for(60, Agent, 200).actions(), [wake("b", 1)]);
    // Many calls in the queue are not a reason either.
    assert_eq!(queue(up_for(0, Batch, 0), 2, 9, "m1", Batch).actions(), []);
}

#[test]
fn second_node_waits_for_threshold() {
    let busy = || {
        Scenario::new()
            .node(online("a").serves(&["m1"]).loaded("m1"))
            .node(off("b").serves(&["m1"]))
            .running(100, "a", "m1", Agent)
    };

    // Interactive: 20 s of waiting.
    assert_eq!(busy().waiting(1, "m1", Interactive, 19).actions(), []);
    assert_eq!(
        busy().waiting(1, "m1", Interactive, 20).actions(),
        [wake("b", 1)]
    );

    // Agent: 60 s.
    assert_eq!(busy().waiting(1, "m1", Agent, 59).actions(), []);
    assert_eq!(busy().waiting(1, "m1", Agent, 60).actions(), [wake("b", 1)]);

    // Batch: 600 s, or 8 batch calls waiting.
    assert_eq!(busy().waiting(1, "m1", Batch, 599).actions(), []);
    assert_eq!(
        busy().waiting(1, "m1", Batch, 600).actions(),
        [wake("b", 1)]
    );
    assert_eq!(queue(busy(), 1, 7, "m1", Batch).actions(), []);
    assert_eq!(queue(busy(), 1, 8, "m1", Batch).actions(), [wake("b", 1)]);

    // The calls that count are those of the same class.
    let mixed = queue(busy(), 1, 7, "m1", Batch).waiting(8, "m1", Agent, 0);
    assert_eq!(mixed.actions(), []);

    // System calls never wake, however long they wait.
    assert_eq!(busy().waiting(1, "m1", System, 100).actions(), []);
}

#[test]
fn queue_threshold_counts_only_calls_left_waiting() {
    // Two calls start at once: eight were queued but only six, then seven, remain.
    let idle = || {
        Scenario::new()
            .node(online("a").serves(&["m1"]).loaded("m1"))
            .node(off("b").serves(&["m1"]))
            .slots("m1", 2)
    };
    assert_eq!(
        queue(idle(), 1, 8, "m1", Batch).actions(),
        [dispatch(1, "a"), dispatch(2, "a")]
    );
    assert_eq!(
        queue(idle(), 1, 10, "m1", Batch).actions(),
        [dispatch(1, "a"), dispatch(2, "a"), wake("b", 3)]
    );
}

#[test]
fn no_third_node_while_one_is_waking() {
    // The wake-up of b already answers the long wait: c stays off.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(node("b", NodePhase::Waking).serves(&["m1"]))
        .node(off("c").serves(&["m1"]))
        .running(100, "a", "m1", Agent)
        .waiting(1, "m1", Interactive, 60);
    assert_eq!(s.actions(), []);

    // The same goes for a node woken a moment ago in this very pass.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(off("b").serves(&["m1"]))
        .node(off("c").serves(&["m1"]))
        .running(100, "a", "m1", Agent)
        .waiting(1, "m1", Interactive, 60)
        .waiting(2, "m1", Interactive, 60);
    assert_eq!(s.actions(), [wake("b", 1)]);
}

#[test]
fn late_waking_node_gets_a_backup() {
    // a is on its way and b could be woken too, but a normal wake-up takes
    // about 40 s: b is only a backup for a node that is late. It is after half
    // the wake timeout (180 s by default).
    let waking = |class, coming_for, waited| {
        Scenario::new()
            .node(
                node("a", NodePhase::Waking)
                    .coming_for(coming_for)
                    .serves(&["m1"]),
            )
            .node(off("b").serves(&["m1"]))
            .waiting(1, "m1", class, waited)
    };
    for class in [Interactive, Agent] {
        assert_eq!(waking(class, 89, 89).actions(), []);
        assert_eq!(waking(class, 90, 90).actions(), [wake("b", 1)]);
        assert_eq!(waking(class, 90, 90).reasons(), ["node_late"]);
        // A long wait that began before does not make the node late.
        assert_eq!(waking(class, 1, 200).actions(), []);
        assert_eq!(waking(class, 89, 200).actions(), []);
    }
    // The call has to have waited too, as for any other node.
    assert_eq!(waking(Interactive, 100, 19).actions(), []);
    assert_eq!(waking(Interactive, 100, 20).actions(), [wake("b", 1)]);
    assert_eq!(waking(Agent, 100, 59).actions(), []);
    assert_eq!(waking(Agent, 100, 60).actions(), [wake("b", 1)]);
    assert_eq!(waking(Batch, 100, 599).actions(), []);
    assert_eq!(waking(Batch, 100, 600).actions(), [wake("b", 1)]);
    // System never wakes.
    assert_eq!(waking(System, 100, 100).actions(), []);

    // The timeout is the policy's.
    let mut patient = waking(Agent, 299, 299);
    patient.policy.wake_timeout_s = 600;
    assert_eq!(patient.actions(), []);
    let mut patient = waking(Agent, 300, 300);
    patient.policy.wake_timeout_s = 600;
    assert_eq!(patient.actions(), [wake("b", 1)]);

    // The queue threshold does not count here: eight batch calls are not
    // a reason to wake a second node while the first is still coming.
    assert_eq!(
        queue(
            Scenario::new()
                .node(node("a", NodePhase::Waking).serves(&["m1"]))
                .node(off("b").serves(&["m1"])),
            1,
            8,
            "m1",
            Batch
        )
        .actions(),
        []
    );

    // Another candidate that is online will take the call when it is free.
    let s = Scenario::new()
        .node(node("a", NodePhase::Waking).coming_for(100).serves(&["m1"]))
        .node(off("b").serves(&["m1"]))
        .node(online("c").serves(&["m1", "m2"]).loaded("m2"))
        .running(100, "c", "m2", Interactive)
        .waiting(1, "m1", Interactive, 90);
    assert_eq!(s.actions(), []);

    // A node woken in this very pass is not late.
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]))
        .node(off("b").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 100)
        .waiting(2, "m1", Interactive, 100);
    assert_eq!(s.actions(), [wake("a", 1)]);
}

#[test]
fn one_backup_for_a_late_node_and_no_more() {
    // With a on its way, the first backup is b; once b is on its way too, the
    // wait is not a reason to wake c and d one after the other.
    let nodes = |b: NodePhase| {
        Scenario::new()
            .node(node("a", NodePhase::Waking).coming_for(90).serves(&["m1"]))
            .node(node("b", b).serves(&["m1"]))
            .node(off("c").serves(&["m1"]))
            .node(off("d").serves(&["m1"]))
            .waiting(1, "m1", Interactive, 90)
    };
    assert_eq!(nodes(NodePhase::Off).actions(), [wake("b", 1)]);
    assert_eq!(nodes(NodePhase::Waking).actions(), []);
}

#[test]
fn a_node_is_woken_at_most_once() {
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m1", Interactive, 0)
        .waiting(3, "m1", Batch, 0);
    assert_eq!(s.actions(), [wake("a", 1)]);

    // Calls for different models that share the node also share the wake-up.
    let s = Scenario::new()
        .node(off("a").serves(&["m1", "m2"]))
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m2", Interactive, 0);
    assert_eq!(s.actions(), [wake("a", 1)]);
}

/// It would be switched on for nothing: whether it is off, going off or could
/// be tried again makes no difference, and another node takes its place.
#[test]
fn a_node_that_calls_may_not_wake_is_left_alone() {
    let retry = NodePhase::Error { retry: true };
    for phase in [NodePhase::Off, NodePhase::ShuttingDown, retry] {
        let calls = |others: &[&str]| {
            let mut hopeless = node("a", phase).serves(&["m1"]);
            hopeless.0.calls_may_wake = false;
            let others = others.iter().map(|id| off(id).serves(&["m1"]));
            let first = Scenario::new().node(hopeless);
            others
                .fold(first, Scenario::node)
                .waiting(1, "m1", Interactive, 299)
                .waiting(2, "m1", Batch, 40_000)
                .actions()
        };
        assert_eq!(calls(&[]), [], "{phase:?}");
        assert_eq!(calls(&["b"]), [wake("b", 1)], "{phase:?}");
    }
}

#[test]
fn wake_prefers_home_then_configuration_order() {
    let nodes = || {
        Scenario::new()
            .node(off("a").serves(&["m1"]))
            .node(off("b").serves(&["m1"]))
            .node(off("c").serves(&["m1"]))
    };
    let call = |s: Scenario| s.waiting(1, "m1", Interactive, 0);
    assert_eq!(call(nodes()).actions(), [wake("a", 1)]);
    assert_eq!(call(nodes().home("m1", "b")).actions(), [wake("b", 1)]);

    // Only candidates can be woken: the home node must list the model...
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]))
        .node(off("b").serves(&["m2"]))
        .home("m1", "b");
    assert_eq!(call(s).actions(), [wake("a", 1)]);

    // ...and a home node that cannot be woken is not chosen.
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]))
        .node(
            node("b", NodePhase::Unreachable)
                .coming_for(20)
                .serves(&["m1"]),
        )
        .home("m1", "b");
    assert_eq!(call(s).actions(), [wake("a", 1)]);
}

#[test]
fn shutting_down_node_is_woken() {
    let s = Scenario::new()
        .node(node("a", NodePhase::ShuttingDown).serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [wake("a", 1)]);
}

#[test]
fn unreachable_node_is_waited_for_not_woken() {
    let s = Scenario::new()
        .node(node("a", NodePhase::Unreachable).serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);

    // Its agent may just be starting again: another node is woken only if it
    // stays away for as long as a call waits before that.
    let away_for = |seconds, class| {
        Scenario::new()
            .node(
                node("a", NodePhase::Unreachable)
                    .coming_for(seconds)
                    .serves(&["m1"]),
            )
            .node(off("b").serves(&["m1"]))
            .waiting(1, "m1", class, 200)
    };
    assert_eq!(away_for(19, Interactive).actions(), []);
    assert_eq!(away_for(20, Interactive).actions(), [wake("b", 1)]);
    assert_eq!(away_for(20, Interactive).reasons(), ["no_node_online"]);
    assert_eq!(away_for(59, Agent).actions(), []);
    assert_eq!(away_for(60, Agent).actions(), [wake("b", 1)]);
}

#[test]
fn error_node_retries_only_when_allowed() {
    let s = Scenario::new()
        .node(node("a", NodePhase::Error { retry: true }).serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [wake("a", 1)]);

    // The one that may not be retried is skipped, the other is tried.
    let s = Scenario::new()
        .node(node("a", NodePhase::Error { retry: false }).serves(&["m1"]))
        .node(node("b", NodePhase::Error { retry: true }).serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [wake("b", 1)]);

    // A node that may not be retried is not a reason to refuse while another is off.
    let s = Scenario::new()
        .node(node("a", NodePhase::Error { retry: false }).serves(&["m1"]))
        .node(off("b").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [wake("b", 1)]);
}

#[test]
fn failed_nodes_reject_interactive_but_batch_waits() {
    let failed = |class| {
        Scenario::new()
            .node(node("a", NodePhase::Error { retry: false }).serves(&["m1"]))
            .node(node("b", NodePhase::Error { retry: false }).serves(&["m1"]))
            .waiting(1, "m1", class, 0)
    };
    for class in [Interactive, Agent, System] {
        assert_eq!(failed(class).actions(), [unservable(1)], "{class:?}");
    }
    // Waiting costs a batch call nothing, and the node may recover.
    assert_eq!(failed(Batch).actions(), []);
}

// ----------------------------------------------------------- node choice

#[test]
fn warm_node_wins_over_home() {
    // a is the home of m1 but holds m2; b already has m1: no swap needed.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m2"))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .home("m1", "a")
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(1, "b")]);

    // Even when a is empty and so would not swap anything either.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .home("m1", "a")
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(1, "b")]);
}

#[test]
fn idle_node_loads_model_instead_of_waking_other() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]))
        .node(off("b").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);

    // Also when it has to give up another model nobody is waiting for.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m2"))
        .node(off("b").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);
}

#[test]
fn home_wins_when_equal() {
    let both = |home: Option<&str>| {
        let s = Scenario::new()
            .node(online("a").serves(&["m1"]))
            .node(online("b").serves(&["m1"]))
            .waiting(1, "m1", Interactive, 0);
        match home {
            Some(node) => s.home("m1", node),
            None => s,
        }
    };
    assert_eq!(both(None).actions(), [dispatch(1, "a")]);
    assert_eq!(both(Some("b")).actions(), [dispatch(1, "b")]);

    // The same when both already hold the model.
    let warm = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .home("m1", "b")
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(warm.actions(), [dispatch(1, "b")]);
}

#[test]
fn session_node_is_preferred() {
    // Both hold the model; b is not the home, but it holds the conversation.
    let world = || {
        Scenario::new()
            .node(online("a").serves(&["m1"]).loaded("m1"))
            .node(online("b").serves(&["m1"]).loaded("m1"))
            .home("m1", "a")
            .waiting(1, "m1", Interactive, 0)
    };
    assert_eq!(world().actions(), [dispatch(1, "a")]);
    assert_eq!(world().session("b").actions(), [dispatch(1, "b")]);

    // A session node that cannot take the call is no obstacle.
    let busy = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m2"))
        .running(100, "b", "m2", Agent)
        .waiting(1, "m1", Interactive, 0)
        .session("b");
    assert_eq!(busy.actions(), [dispatch(1, "a")]);
    let down = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(off("b").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0)
        .session("b");
    assert_eq!(down.actions(), [dispatch(1, "a")]);
}

#[test]
fn session_node_does_not_force_a_swap() {
    // The conversation is on a, but a has moved on to m2 and is not in memory
    // any more: b has m1 loaded, and a reload is worth less than that.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m2"))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .waiting(1, "m1", Interactive, 0)
        .session("a");
    assert_eq!(s.actions(), [dispatch(1, "b")]);
    assert_eq!(s.reasons(), ["model_loaded"]);

    // Within a tier the conversation still decides: both would swap.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m2"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m2"))
        .waiting(1, "m1", Interactive, 0)
        .session("b");
    assert_eq!(s.actions(), [dispatch(1, "b")]);

    // When the session node is the only way in, the log says what happens
    // there: a swap, not a session.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m2"))
        .waiting(1, "m1", Interactive, 0)
        .session("a");
    assert_eq!(s.actions(), [dispatch(1, "a")]);
    assert_eq!(s.reasons(), ["swap_model"]);
}

#[test]
fn respects_slots() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Interactive)
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m1", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);

    // Calls started in this pass fill the slots too.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .slots("m1", 2);
    let s = queue(s, 1, 4, "m1", Interactive);
    assert_eq!(s.actions(), [dispatch(1, "a"), dispatch(2, "a")]);
}

#[test]
fn decisions_in_the_pass_count_for_the_next_calls() {
    // The first call takes the idle node and loads m1 on it, so the second,
    // for another model, cannot take it in the same pass.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]))
        .waiting(1, "m1", Batch, 0)
        .waiting(2, "m2", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);

    // With a second idle node each gets its own.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]))
        .node(online("b").serves(&["m1", "m2"]))
        .waiting(1, "m1", Batch, 0)
        .waiting(2, "m2", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "a"), dispatch(2, "b")]);
}

// ------------------------------------------------------- model swapping

#[test]
fn no_swap_while_same_model_waits() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m1", Batch, 0)
        .waiting(2, "m2", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);

    // The order of arrival does not matter: m2 came first and still waits.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m2", Batch, 0)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);

    // Once nobody waits for m1, m2 may take the node.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m2", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);
}

#[test]
fn higher_class_may_swap() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m1", Batch, 0)
        .waiting(2, "m2", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);

    // Agent over batch too, but not over a call of its own class.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m1", Batch, 0)
        .waiting(2, "m2", Agent, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m2", Agent, 0)
        .waiting(2, "m1", Agent, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
}

#[test]
fn long_wait_allows_the_swap() {
    // 600 s is the limit for batch: past it the call takes the node even
    // though a younger call for the loaded model is waiting.
    let world = |waited| {
        Scenario::new()
            .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
            .waiting(1, "m2", Batch, waited)
            .waiting(2, "m1", Batch, 0)
    };
    assert_eq!(world(599).actions(), [dispatch(2, "a")]);
    assert_eq!(world(600).actions(), [dispatch(1, "a")]);

    // Interactive calls lose patience sooner: 120 s.
    let world = |waited| {
        Scenario::new()
            .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
            .waiting(1, "m2", Interactive, waited)
            .waiting(2, "m1", Interactive, waited)
    };
    assert_eq!(world(119).actions(), [dispatch(2, "a")]);
    assert_eq!(world(120).actions(), [dispatch(1, "a")]);
}

#[test]
fn a_node_with_active_calls_never_swaps() {
    // The agent call has waited past its swap limit, and still m1 is being served.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .waiting(1, "m2", Agent, 700);
    assert_eq!(s.actions(), []);
}

#[test]
fn active_calls_decide_the_model_of_a_node_still_loading() {
    // The node still reports the old model while its new one starts: the
    // calls already sent are what counts.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m2", 2)
        .running(100, "a", "m2", Agent)
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m2", Batch, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
}

#[test]
fn starved_call_reserves_node() {
    // m2 has waited 600 s and a is busy with m1, which has a free slot.
    let world = |m2_waited, new_class| {
        Scenario::new()
            .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
            .slots("m1", 2)
            .running(100, "a", "m1", Batch)
            .waiting(1, "m2", Batch, m2_waited)
            .waiting(2, "m1", new_class, 0)
    };
    assert_eq!(world(599, Batch).actions(), [dispatch(2, "a")]);
    assert_eq!(world(600, Batch).actions(), []);

    // A batch call that has waited 600 s also counts as an agent call, so a
    // new agent call is no better than it. Only interactive ones go ahead.
    assert_eq!(world(600, System).actions(), []);
    assert_eq!(world(600, Agent).actions(), []);
    assert_eq!(world(600, Interactive).actions(), [dispatch(2, "a")]);
}

#[test]
fn reserved_node_is_taken_as_soon_as_it_is_free() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .waiting(1, "m2", Batch, 600)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);
}

#[test]
fn reservation_covers_every_node_that_could_serve_the_starved_call() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .running(101, "b", "m1", Batch)
        .waiting(1, "m2", Batch, 600)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), []);

    // A node that cannot serve m2 is not reserved.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .running(101, "b", "m1", Batch)
        .waiting(1, "m2", Batch, 600)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(2, "b")]);
}

#[test]
fn starved_call_does_not_block_when_its_model_is_served_elsewhere() {
    // m2 waits for a slot on b, where it is loaded: a swap on a would be
    // needless, so a keeps taking m1 calls.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m2"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .running(101, "b", "m2", Batch)
        .waiting(1, "m2", Batch, 600)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
}

#[test]
fn calls_older_than_the_starved_one_are_not_held_back() {
    // They arrived first, so they are served first.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 3)
        .running(100, "a", "m1", Batch)
        .waiting(1, "m1", Batch, 700)
        .waiting(2, "m2", Batch, 600)
        .waiting(3, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "a")]);
}

#[test]
fn a_swap_lets_an_earlier_call_for_the_same_model_join() {
    // Call 2 has waited long enough to take the node from m1; call 1, for the
    // same model, has not and could not go before it. The node switches to m2
    // anyway, so call 1 follows in the same plan: planning once is enough.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m2", 2)
        .waiting(1, "m2", Agent, 0)
        .waiting(2, "m2", Agent, 600)
        .waiting(3, "m1", Agent, 0);
    assert_eq!(s.actions(), [dispatch(2, "a"), dispatch(1, "a")]);
    assert_eq!(s.reasons(), ["swap_model", "model_loaded"]);
}

#[test]
fn a_reservation_holds_back_the_calls_after_it_only() {
    // Call 3 is starved for m1, which the node is leaving: it reserves the
    // node. Call 1 came before it and still joins; call 4 came after it and
    // waits, though m2 has a slot left.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m2", 3)
        .waiting(1, "m2", Agent, 0)
        .waiting(2, "m2", Agent, 600)
        .waiting(3, "m1", Agent, 600)
        .waiting(4, "m2", Agent, 0);
    assert_eq!(s.actions(), [dispatch(2, "a"), dispatch(1, "a")]);
}

#[test]
fn promoted_batch_ranks_as_agent() {
    // One slot, two calls. A batch call that waited 600 s stands with the
    // agent calls and, being older, goes first...
    let promoted = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .waiting(1, "m1", Batch, 600)
        .waiting(2, "m1", Agent, 0);
    assert_eq!(promoted.actions(), [dispatch(1, "a")]);

    // ...a younger batch call does not.
    let plain = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .waiting(1, "m1", Batch, 599)
        .waiting(2, "m1", Agent, 0);
    assert_eq!(plain.actions(), [dispatch(2, "a")]);

    // The promotion only changes the order: the batch call keeps the timers
    // of its own class and is not given up on before 12 h.
    let batch = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .waiting(1, "m1", Batch, 43_199);
    assert_eq!(batch.actions(), [dispatch(1, "a")]);
}

// ------------------------------------------------------------ preemption

#[test]
fn an_interactive_call_preempts_one_batch() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(100, "a")]);

    // Only one, even though two could go. If two calls wait, one for each.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .running(101, "a", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "a")]);
    let s = s.waiting(2, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "a"), preempt_for(2, 100, "a")]);
}

#[test]
fn no_second_preempt_while_one_is_in_progress() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .preempting()
        .running(101, "a", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);

    // The interruption was for a call that has gone: the place is there for
    // the taking, and no other call is interrupted on another node.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Batch)
        .preempting()
        .running(101, "b", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);

    // An interruption on a node the call cannot use is none of its business.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(online("b").serves(&["m2"]).loaded("m2"))
        .running(100, "a", "m1", Batch)
        .preempting()
        .running(101, "b", "m2", Batch)
        .waiting(1, "m2", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "b")]);
}

#[test]
fn freed_slot_is_kept_for_the_interactive_call() {
    // m1 fills the node with batch calls and the interactive call wants m2:
    // the node has to be emptied, and none of the calls sent away comes back
    // before the interactive call has had it.
    for slots in [2u64, 3] {
        let mut s = Scenario::new()
            .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
            .slots("m1", slots as u32);
        for call in 100..100 + slots {
            s = s.running(call, "a", "m1", Batch);
        }
        let steps = s.waiting(1, "m2", Interactive, 0).run(4);

        let all = (100..100 + slots).rev();
        let mut expected = vec![all.map(|call| preempt(call, "a")).collect()];
        expected.push(vec![dispatch(1, "a")]);
        expected.extend([vec![], vec![]]);
        assert_eq!(steps, expected, "{slots} slots");
    }
}

#[test]
fn lower_classes_stay_out_of_a_node_being_emptied() {
    // Batch call 101 was sent away a second ago; call 100 is the next to go.
    let world = || {
        Scenario::new()
            .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
            .slots("m1", 2)
            .running(100, "a", "m1", Batch)
            .waiting(101, "m1", Batch, 0)
            .waiting(102, "m1", Agent, 0)
            .waiting(103, "m1", System, 0)
    };
    // Without a call that waits to have the node, they would come back...
    assert_eq!(world().actions(), [dispatch(102, "a")]);
    // ...with one, they do not, and the next call is interrupted.
    let s = world().waiting(1, "m2", Interactive, 0);
    assert_eq!(s.actions(), [preempt(100, "a")]);
}

#[test]
fn interactive_calls_are_not_kept_out_of_a_node_being_emptied() {
    // Only lower classes are kept out. Call 2 takes the free slot, and the
    // interruption that would not give call 1 a place any more is not made.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .waiting(1, "m2", Interactive, 0)
        .waiting(2, "m1", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
}

#[test]
fn the_node_is_free_for_everybody_once_the_interactive_call_goes_elsewhere() {
    // b can take call 1 at once: nobody empties a, and call 101 comes back.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m2"]))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .waiting(1, "m2", Interactive, 0)
        .waiting(101, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(1, "b"), dispatch(101, "a")]);
}

#[test]
fn no_preemption_on_a_reserved_node_the_call_cannot_enter() {
    // Call 1 has waited 130 s for m2 and keeps the node for itself; call 2
    // is for m1, which the node holds with a free slot, but it came after.
    // Interrupting the batch call would give call 2 nothing.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 3)
        .running(100, "a", "m1", Agent)
        .running(101, "a", "m1", Batch)
        .waiting(1, "m2", Interactive, 130)
        .waiting(2, "m1", Interactive, 5);
    assert_eq!(s.actions(), []);

    // Had call 2 come first, nothing would hold it back.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 3)
        .running(100, "a", "m1", Agent)
        .running(101, "a", "m1", Batch)
        .waiting(2, "m1", Interactive, 135)
        .waiting(1, "m2", Interactive, 130);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
}

#[test]
fn a_call_dispatched_by_one_plan_is_not_preempted_by_the_next() {
    // Interactive call 1 wants m2 and would empty a; interactive call 2 takes
    // a's free place first, and batch call 300 would have gone to b, the next
    // node call 1 can empty. The interactive calls settle before the others:
    // b is kept clear and its batch call is the one to go.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .running(110, "b", "m1", Batch)
        .waiting(1, "m2", Interactive, 0)
        .waiting(2, "m1", Interactive, 0)
        .waiting(300, "m1", Batch, 0);
    assert_eq!(s.actions(), [dispatch(2, "a"), preempt(110, "b")]);
    assert_eq!(
        s.run(3),
        [
            vec![dispatch(2, "a"), preempt(110, "b")],
            vec![dispatch(1, "b")],
            vec![]
        ]
    );
}

#[test]
fn the_node_that_holds_the_model_is_emptied_before_the_session_node() {
    // a holds m1 with three batch calls and the conversation; b holds m2 with
    // one batch call. One interruption on b and no swap, against three on a.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m2"]).loaded("m2"))
        .slots("m1", 3)
        .running(100, "a", "m1", Batch)
        .running(101, "a", "m1", Batch)
        .running(102, "a", "m1", Batch)
        .running(110, "b", "m2", Batch)
        .waiting(1, "m2", Interactive, 0)
        .session("a");
    assert_eq!(s.actions(), [preempt(110, "b")]);
    assert_eq!(
        s.run(3),
        [vec![preempt(110, "b")], vec![dispatch(1, "b")], vec![]]
    );
}

/// Two nodes, each with a batch call in the only place, and two interactive
/// calls: each has a place of its own on the way at once. The second does not
/// wait for the first to have had its own.
#[test]
fn two_interactive_calls_have_a_node_each_emptied() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Batch)
        .running(101, "b", "m1", Batch)
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(100, "a"), preempt_for(2, 101, "b")]);
    assert_eq!(
        s.run(3)[1..],
        [vec![dispatch(1, "a"), dispatch(2, "b")], vec![]]
    );
}

/// The place that is on its way for one call is not counted by another, be it
/// the first of the two or not: neither waits for the other, and nobody is
/// interrupted twice over.
#[test]
fn a_place_on_its_way_is_for_one_call() {
    let world = |on_a_for| {
        Scenario::new()
            .node(online("a").serves(&["m1"]).loaded("m1"))
            .node(online("b").serves(&["m1"]).loaded("m1"))
            .running(100, "a", "m1", Batch)
            .preempting_for(on_a_for)
            .running(101, "b", "m1", Batch)
            .waiting(1, "m1", Interactive, 0)
            .waiting(2, "m1", Interactive, 0)
    };
    assert_eq!(world(1).actions(), [preempt_for(2, 101, "b")]);
    assert_eq!(world(2).actions(), [preempt_for(1, 101, "b")]);
}

/// Two calls for the same model both fit on the node that is emptied for the
/// first: no other is emptied for the second. A third would not fit.
#[test]
fn calls_for_the_same_model_share_the_node_that_is_emptied() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m2", 2)
        .running(100, "a", "m1", Batch)
        .running(110, "b", "m1", Batch)
        .waiting(1, "m2", Interactive, 0)
        .waiting(2, "m2", Interactive, 0);
    assert_eq!(s.actions(), [preempt(100, "a")]);
    let s = s.waiting(3, "m2", Interactive, 0);
    assert_eq!(s.actions(), [preempt(100, "a"), preempt_for(3, 110, "b")]);
    assert_eq!(
        s.run(3)[1..],
        [
            vec![dispatch(1, "a"), dispatch(2, "a"), dispatch(3, "b")],
            vec![]
        ]
    );
}

/// Call 100 has left the node, call 101 is about to: the free place is not for
/// a later call that wants the model the node is giving up, or call 1 would
/// have had the node emptied for nothing.
#[test]
fn a_node_being_emptied_is_not_filled_again_by_a_later_call() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(101, "a", "m1", Batch)
        .preempting_for(1)
        .waiting(1, "m2", Interactive, 5)
        .waiting(2, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);
    // One that came first has the place all the same.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(101, "a", "m1", Batch)
        .preempting_for(1)
        .waiting(2, "m1", Interactive, 5)
        .waiting(1, "m2", Interactive, 0);
    assert_eq!(s.actions(), [dispatch(2, "a")]);
}

/// The two want different models: they do not count on the same node, and a
/// batch call that waits is not sent to the other one, to be interrupted there
/// as soon as the first call has gone.
#[test]
fn two_interactive_calls_do_not_count_on_the_same_node() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2", "m3"]).loaded("m3"))
        .node(online("b").serves(&["m1", "m2", "m3"]).loaded("m3"))
        .slots("m3", 2)
        .running(100, "a", "m3", Batch)
        .running(110, "b", "m3", Batch)
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m2", Interactive, 0)
        .waiting(300, "m3", Batch, 0);
    let steps = s.run(3);
    let started: Vec<_> = steps.concat();
    assert!(!started.contains(&dispatch(300, "b")), "{steps:?}");
    assert_eq!(steps[1], [dispatch(1, "a"), dispatch(2, "b")], "{steps:?}");
}

/// A node that has to give up its model is emptied all at once. One call at a
/// time, the one that stays could begin its answer in the meantime: the place
/// is lost, and the call that has left was interrupted for nothing.
#[test]
fn a_node_is_emptied_all_at_once() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 3)
        .running(100, "a", "m1", Batch)
        .running(101, "a", "m1", Batch)
        .running(102, "a", "m1", Batch)
        .waiting(1, "m2", Interactive, 0);
    assert_eq!(
        s.actions(),
        [preempt(102, "a"), preempt(101, "a"), preempt(100, "a")]
    );
}

#[test]
fn non_preemptible_batch_is_left_alone() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Batch)
        .not_preemptible()
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);
}

#[test]
fn agent_does_not_preempt() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Batch)
        .waiting(1, "m1", Agent, 0);
    assert_eq!(s.actions(), []);
}

#[test]
fn only_batch_calls_are_preempted() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Agent)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);

    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", System)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), []);
}

#[test]
fn preempt_prefers_the_node_that_already_has_the_model() {
    // On b the slot comes free for m1 at once; on a the node would first have
    // to give up m2.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m2"))
        .node(online("b").serves(&["m1", "m2"]).loaded("m1"))
        .running(100, "a", "m2", Batch)
        .running(101, "b", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "b")]);
}

#[test]
fn preempt_only_when_it_gives_the_call_a_place() {
    // An agent call stays on a: interrupting the batch call beside it would
    // not let m2 in.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Agent)
        .running(101, "a", "m1", Batch)
        .waiting(1, "m2", Interactive, 0);
    assert_eq!(s.actions(), []);

    // For m1 it would: a slot comes free.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Agent)
        .running(101, "a", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "a")]);

    // When only batch calls hold the node, they can all go.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .running(101, "a", "m1", Batch)
        .waiting(1, "m2", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "a"), preempt(100, "a")]);
}

#[test]
fn preempt_only_on_candidate_nodes() {
    // In maintenance, a node is left alone even though it would serve the call.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1").maintenance())
        .node(online("b").serves(&["m1"]).loaded("m1"))
        .running(100, "a", "m1", Batch)
        .running(101, "b", "m1", Batch)
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "b")]);

    // A node that does not list the model is no use either.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1"))
        .node(online("b").serves(&["m2"]).loaded("m2"))
        .running(100, "a", "m1", Batch)
        .running(101, "b", "m2", Batch)
        .waiting(1, "m2", Interactive, 0);
    assert_eq!(s.actions(), [preempt(101, "b")]);
}

// ----------------------------------------------- expiry and unservable

#[test]
fn expired_call() {
    let world = |waited| {
        Scenario::new()
            .node(online("a").serves(&["m1"]).loaded("m1"))
            .running(100, "a", "m1", Agent)
            .waiting(1, "m1", Interactive, waited)
    };
    assert_eq!(world(299).actions(), []);
    assert_eq!(world(300).actions(), [expire(1)]);

    // One limit per class: 300 s, 900 s, 12 h, 120 s.
    for (class, limit) in [
        (Interactive, 300),
        (Agent, 900),
        (Batch, 43_200),
        (System, 120),
    ] {
        let at = |waited| {
            Scenario::new()
                .node(online("a").serves(&["m1"]).loaded("m1"))
                .running(100, "a", "m1", Agent)
                .waiting(1, "m1", class, waited)
                .actions()
        };
        assert_ne!(at(limit - 1), [expire(1)], "{class:?}");
        assert_eq!(at(limit), [expire(1)], "{class:?}");
    }
}

#[test]
fn expiry_is_decided_before_anything_else() {
    // An expired call is neither served nor refused, and neither does it
    // hold up the others.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m2", Interactive, 300)
        .waiting(2, "m9", Interactive, 300)
        .waiting(3, "m1", Interactive, 0);
    assert_eq!(s.actions(), [expire(1), expire(2), dispatch(3, "a")]);

    // An expired call for the loaded model no longer keeps m2 out.
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .waiting(1, "m1", Interactive, 300)
        .waiting(2, "m2", Interactive, 0);
    assert_eq!(s.actions(), [expire(1), dispatch(2, "a")]);
}

#[test]
fn unknown_everywhere_is_unservable() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]))
        .node(off("b").serves(&["m1"]))
        .waiting(1, "m9", Interactive, 0)
        .waiting(2, "m9", Batch, 0)
        .waiting(3, "m9", System, 0);
    assert_eq!(s.actions(), [unservable(1), unservable(2), unservable(3)]);
}

#[test]
fn model_without_a_spec_is_unservable() {
    // The slots of a model are known from its spec only.
    let mut s = Scenario::new()
        .node(online("a").serves(&["m1"]))
        .waiting(1, "m1", Interactive, 0);
    s.models.clear();
    assert_eq!(s.actions(), [unservable(1)]);
    assert_eq!(s.reasons(), ["unknown_model"]);
}

#[test]
fn maintenance_excludes_node() {
    // The only node that has the model is in maintenance.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1").maintenance())
        .waiting(1, "m1", Interactive, 0)
        .waiting(2, "m1", Batch, 0);
    assert_eq!(s.actions(), [unservable(1), unservable(2)]);

    // With another one, traffic goes there; the first is never touched.
    let s = Scenario::new()
        .node(online("a").serves(&["m1"]).loaded("m1").maintenance())
        .node(online("b").serves(&["m1"]))
        .home("m1", "a")
        .waiting(1, "m1", Interactive, 0)
        .session("a");
    assert_eq!(s.actions(), [dispatch(1, "b")]);

    // Nor is an off node in maintenance woken.
    let s = Scenario::new()
        .node(off("a").serves(&["m1"]).maintenance())
        .node(off("b").serves(&["m1"]))
        .home("m1", "a")
        .waiting(1, "m1", Interactive, 0);
    assert_eq!(s.actions(), [wake("b", 1)]);
}

// ----------------------------------------------------------- the log

#[test]
fn reasons_are_short_stable_words() {
    let reason = |s: Scenario| s.reasons();

    assert_eq!(
        reason(
            Scenario::new()
                .node(off("a").serves(&["m1"]))
                .waiting(1, "m1", Interactive, 0)
        ),
        ["no_node_online"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(online("a").serves(&["m1"]).loaded("m1"))
                .node(off("b").serves(&["m1"]))
                .running(100, "a", "m1", Agent)
                .waiting(1, "m1", Interactive, 20)
        ),
        ["waited_long"]
    );
    assert_eq!(
        reason(queue(
            Scenario::new()
                .node(online("a").serves(&["m1"]).loaded("m1"))
                .node(off("b").serves(&["m1"]))
                .running(100, "a", "m1", Agent),
            1,
            8,
            "m1",
            Batch
        )),
        ["queue_long"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(node("a", NodePhase::Waking).coming_for(90).serves(&["m1"]))
                .node(off("b").serves(&["m1"]))
                .waiting(1, "m1", Interactive, 90)
        ),
        ["node_late"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(online("a").serves(&["m1"]).loaded("m1"))
                .running(100, "a", "m1", Batch)
                .waiting(1, "m1", Interactive, 0)
        ),
        ["interactive_needs_place"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(online("a").serves(&["m1"]).loaded("m1"))
                .waiting(1, "m1", Interactive, 300)
        ),
        ["max_wait_exceeded"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(online("a").serves(&["m1"]))
                .node(online("b").serves(&["m2"]).maintenance())
                .waiting(1, "m2", Interactive, 0)
        ),
        ["no_node_for_model"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(online("a").serves(&["m1"]))
                .waiting(1, "m9", Interactive, 0)
        ),
        ["unknown_model"]
    );
    assert_eq!(
        reason(
            Scenario::new()
                .node(node("a", NodePhase::Error { retry: false }).serves(&["m1"]))
                .waiting(1, "m1", Interactive, 0)
        ),
        ["all_nodes_failed"]
    );

    // One word per way of being placed.
    let placed = |node: Node, session: bool| {
        let s = Scenario::new()
            .node(node.serves(&["m1", "m2"]))
            .waiting(1, "m1", Interactive, 0);
        reason(if session { s.session("a") } else { s })
    };
    assert_eq!(placed(online("a").loaded("m1"), false), ["model_loaded"]);
    assert_eq!(placed(online("a").loaded("m2"), false), ["swap_model"]);
    assert_eq!(placed(online("a"), false), ["load_model"]);
    assert_eq!(placed(online("a").loaded("m1"), true), ["session_node"]);
    // The session does not hide a swap or a load.
    assert_eq!(placed(online("a").loaded("m2"), true), ["swap_model"]);
    assert_eq!(placed(online("a"), true), ["load_model"]);
}

#[test]
fn plan_is_deterministic() {
    let s = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(off("b").serves(&["m1", "m2"]))
        .node(online("c").serves(&["m2"]))
        .slots("m1", 2)
        .home("m2", "c")
        .running(100, "a", "m1", Batch)
        .waiting(1, "m2", Batch, 700)
        .waiting(2, "m1", Interactive, 30)
        .waiting(3, "m1", Batch, 5)
        .waiting(4, "m2", System, 1)
        .waiting(5, "m9", Agent, 0);
    let first = s.decisions();
    assert!(!first.is_empty());
    assert_eq!(first, s.decisions());
    assert_eq!(first, s.decisions());

    // And it does not depend on how the world was built.
    let again = Scenario::new()
        .node(online("a").serves(&["m1", "m2"]).loaded("m1"))
        .node(off("b").serves(&["m1", "m2"]))
        .node(online("c").serves(&["m2"]))
        .home("m2", "c")
        .slots("m1", 2)
        .running(100, "a", "m1", Batch)
        .waiting(1, "m2", Batch, 700)
        .waiting(2, "m1", Interactive, 30)
        .waiting(3, "m1", Batch, 5)
        .waiting(4, "m2", System, 1)
        .waiting(5, "m9", Agent, 0);
    assert_eq!(first, again.decisions());
}
