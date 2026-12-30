#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What must hold for any world, not just the ones the scenarios describe:
//! the decisions are consistent with each other and with the world, applying
//! them leaves the nodes within their limits, planning again changes nothing,
//! and over time no call is left waiting while its node keeps serving others.

use std::collections::{BTreeMap, BTreeSet};
use std::time::Duration;

use deceneo_gateway::routing::{
    Active, CallId, Decision, NodePhase, NodeView, PlanAction, Waiting, World, plan,
};
use deceneo_proto::{ClassPolicy, ModelId, ModelSpec, NodeId, Policy, TrafficClass};
use proptest::collection::vec;
use proptest::prelude::*;

const MODELS: usize = 4;
const NODES: usize = 4;
const CLASSES: [TrafficClass; 4] = [
    TrafficClass::Interactive,
    TrafficClass::Agent,
    TrafficClass::Batch,
    TrafficClass::System,
];

fn model_id(index: usize) -> ModelId {
    ModelId::new(format!("m{index}")).unwrap()
}

fn node_id(index: usize) -> NodeId {
    NodeId::new(format!("n{index}")).unwrap()
}

fn class_policy(policy: &Policy, class: TrafficClass) -> &ClassPolicy {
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

// ------------------------------------------------------- random worlds

/// What a random node is made of; `build` turns it into a consistent one.
#[derive(Debug, Clone)]
struct NodeGene {
    phase: u8,
    /// How long it has been on its way, or up without being ready.
    coming_s: u64,
    ready: bool,
    maintenance: bool,
    calls_may_wake: bool,
    lists: Vec<bool>,
    /// A model index, or past the last one: nothing loaded.
    loaded: u8,
    /// The node still reports another model than the one its calls use.
    stale: bool,
    busy_with: u8,
    /// (class, may be preempted, is being preempted, for which of the calls that
    /// wait) of the calls it may run.
    running: Vec<(u8, bool, bool, u8)>,
}

#[derive(Debug, Clone)]
struct WaitingGene {
    /// Past the last model: a model nobody knows.
    model: u8,
    class: u8,
    waited_s: u64,
    /// Past the last node: a node that does not exist.
    session: Option<u8>,
}

#[derive(Debug, Clone)]
struct WorldGene {
    nodes: Vec<NodeGene>,
    /// Slots and home of each model.
    models: Vec<(u32, Option<u8>)>,
    waiting: Vec<WaitingGene>,
    tight_policy: bool,
}

/// A call that is not in the queue any more.
const GONE: u64 = 1_000_000;

fn node_gene() -> impl Strategy<Value = NodeGene> {
    (
        (0u8..10, 0u64..180),
        prop_oneof![4 => Just(true), 1 => Just(false)],
        prop_oneof![9 => Just((false, true)), 1 => Just((true, true)), 3 => Just((false, false))],
        vec(prop_oneof![3 => Just(true), 1 => Just(false)], MODELS),
        0u8..=MODELS as u8,
        any::<bool>(),
        0u8..MODELS as u8,
        vec(
            (
                prop_oneof![4 => Just(2u8), 1 => 0u8..4],
                prop_oneof![4 => Just(true), 1 => Just(false)],
                prop_oneof![4 => Just(false), 1 => Just(true)],
                0u8..6,
            ),
            0..=3,
        ),
    )
        .prop_map(
            |(
                (phase, coming_s),
                ready,
                (maintenance, calls_may_wake),
                lists,
                loaded,
                stale,
                busy_with,
                running,
            )| NodeGene {
                phase,
                coming_s,
                ready,
                maintenance,
                calls_may_wake,
                lists,
                loaded,
                stale,
                busy_with,
                running,
            },
        )
}

fn waited_s() -> impl Strategy<Value = u64> {
    // Around the thresholds of the default policy, and anywhere.
    prop_oneof![
        8 => 0u64..30,
        4 => 15u64..125,
        1 => 290u64..310,
        3 => 580u64..620,
        1 => 890u64..910,
        1 => 0u64..60_000,
    ]
}

fn waiting_gene() -> impl Strategy<Value = WaitingGene> {
    (
        prop_oneof![15 => 0u8..MODELS as u8, 1 => Just(MODELS as u8)],
        prop_oneof![3 => Just(0u8), 3 => Just(2u8), 1 => Just(1u8), 1 => Just(3u8)],
        waited_s(),
        prop::option::of(0u8..=NODES as u8),
    )
        .prop_map(|(model, class, waited_s, session)| WaitingGene {
            model,
            class,
            waited_s,
            session,
        })
}

fn random_world_gene() -> impl Strategy<Value = WorldGene> {
    (
        vec(node_gene(), 1..=NODES),
        vec((1u32..=3, prop::option::of(0u8..NODES as u8)), MODELS),
        vec(waiting_gene(), 0..=30),
        any::<bool>(),
    )
        .prop_map(|(nodes, models, waiting, tight_policy)| WorldGene {
            nodes,
            models,
            waiting,
            tight_policy,
        })
}

/// Worlds where a node is full of batch calls that can be interrupted,
/// interactive calls want other models, and lower classes want the model it
/// holds: the hard case of preemption, which random worlds rarely make.
fn crowded_world_gene() -> impl Strategy<Value = WorldGene> {
    // Not all the nodes can take all the models, or any of them would do.
    let lists = vec(prop_oneof![4 => Just(true), 1 => Just(false)], MODELS);
    let batch = (prop_oneof![3 => Just(false), 1 => Just(true)], 0u8..8)
        .prop_map(|(preempting, other)| (2, true, preempting, other));
    let node = (any::<bool>(), 0u8..MODELS as u8, lists, vec(batch, 1..=3)).prop_map(
        |(stale, busy_with, mut lists, running)| {
            lists[busy_with as usize] = true;
            NodeGene {
                phase: 2,
                coming_s: 0,
                ready: true,
                maintenance: false,
                calls_may_wake: true,
                lists,
                loaded: busy_with,
                stale,
                busy_with,
                running,
            }
        },
    );
    let waiting =
        (0u8..MODELS as u8, 0u8..4, 0u64..30).prop_map(|(model, class, waited_s)| WaitingGene {
            model,
            class,
            waited_s,
            session: None,
        });
    (
        vec(node, 1..=3),
        vec((1u32..=3, Just(None)), MODELS),
        vec(waiting, 1..=8),
        any::<bool>(),
    )
        .prop_map(|(nodes, models, waiting, tight_policy)| WorldGene {
            nodes,
            models,
            waiting,
            tight_policy,
        })
}

fn world_gene() -> impl Strategy<Value = WorldGene> {
    prop_oneof![4 => random_world_gene(), 1 => crowded_world_gene()]
}

/// Short timers so that small waits cross the thresholds too.
fn tight_policy() -> Policy {
    let mut policy = Policy::default();
    policy.interactive.swap_after_s = 5;
    policy.interactive.wake_extra_after_s = Some(3);
    policy.interactive.wake_extra_queue = Some(2);
    policy.agent.swap_after_s = 10;
    policy.agent.wake_extra_queue = Some(3);
    policy.batch.swap_after_s = 15;
    policy.batch.wake_extra_queue = Some(2);
    policy.batch_promote_after_s = 12;
    policy
}

/// A world that obeys the rules the planner may rely on: calls within the
/// slots of their model, one model per node, only online nodes run calls.
fn build(gene: &WorldGene) -> (World, BTreeMap<ModelId, ModelSpec>, Policy) {
    let models: BTreeMap<ModelId, ModelSpec> = gene
        .models
        .iter()
        .enumerate()
        .map(|(index, &(slots, home))| {
            let spec = ModelSpec {
                id: model_id(index),
                upstream: None,
                slots,
                home: home
                    .filter(|&n| (n as usize) < gene.nodes.len())
                    .map(|n| node_id(n as usize)),
            };
            (spec.id.clone(), spec)
        })
        .collect();

    let mut nodes = Vec::new();
    let mut active = Vec::new();
    let mut next_call = 0;
    for (index, node) in gene.nodes.iter().enumerate() {
        let phase = match node.phase {
            0 => NodePhase::Off,
            1 => NodePhase::Waking,
            2..=5 => NodePhase::Online,
            6 => NodePhase::ShuttingDown,
            7 => NodePhase::Unreachable,
            8 => NodePhase::Error { retry: true },
            _ => NodePhase::Error { retry: false },
        };
        let listed = |model: usize| node.lists[model];
        let has_loaded = (node.loaded as usize) < MODELS && listed(node.loaded as usize);
        let mut loaded = has_loaded.then(|| model_id(node.loaded as usize));

        if phase == NodePhase::Online {
            // The first model it lists from `busy_with` on, within its slots.
            let busy = (0..MODELS)
                .map(|offset| (node.busy_with as usize + offset) % MODELS)
                .find(|&m| listed(m));
            if let Some(model) = busy {
                let slots = gene.models[model].0 as usize;
                for &(class, preemptible, preempting, other) in node.running.iter().take(slots) {
                    let class = CLASSES[class as usize];
                    let batch = class == TrafficClass::Batch;
                    // Only for an interactive call; one that is not there, or is
                    // of another class, stands for one that has gone.
                    let other = gene.waiting.get(other as usize).map_or(GONE, |w| {
                        let interactive = CLASSES[w.class as usize] == TrafficClass::Interactive;
                        if interactive {
                            1000 + u64::from(other)
                        } else {
                            GONE
                        }
                    });
                    active.push(Active {
                        call: CallId(next_call),
                        node: node_id(index),
                        model: model_id(model),
                        class,
                        preemptible: batch && preemptible,
                        preempting: batch && preempting,
                        preempted_for: (batch && preempting).then_some(CallId(other)),
                    });
                    next_call += 1;
                }
                if !node.running.is_empty() && !node.stale {
                    loaded = Some(model_id(model));
                }
            }
        }
        nodes.push(NodeView {
            id: node_id(index),
            phase,
            cause: None,
            never_ready: 0,
            calls_may_wake: node.calls_may_wake,
            held_off_until: None,
            coming_for: match phase {
                NodePhase::Waking | NodePhase::Unreachable => secs(node.coming_s),
                NodePhase::Online if !node.ready => secs(node.coming_s),
                _ => Duration::ZERO,
            },
            ready: node.ready,
            maintenance: node.maintenance,
            loaded,
            models: (0..MODELS).filter(|&m| listed(m)).map(model_id).collect(),
        });
    }

    let waiting = gene
        .waiting
        .iter()
        .enumerate()
        .map(|(index, w)| Waiting {
            call: CallId(1000 + index as u64),
            model: if (w.model as usize) < MODELS {
                model_id(w.model as usize)
            } else {
                ModelId::new("unknown").unwrap()
            },
            class: CLASSES[w.class as usize],
            waited: secs(w.waited_s),
            session_node: w.session.map(|n| node_id(n as usize)),
        })
        .collect();

    let policy = if gene.tight_policy {
        tight_policy()
    } else {
        Policy::default()
    };
    (
        World {
            nodes,
            waiting,
            active,
        },
        models,
        policy,
    )
}

// ------------------------------------------------------------- checks

/// The world as the scheduler would see it after carrying out the decisions.
/// `loaded` is left as it was: llama-swap lags behind the calls.
fn apply(world: &World, decisions: &[Decision]) -> World {
    let mut next = world.clone();
    for decision in decisions {
        match &decision.action {
            PlanAction::Dispatch { call, node } => {
                let waiting = take(&mut next, *call);
                next.active.push(Active {
                    call: *call,
                    node: node.clone(),
                    model: waiting.model,
                    class: waiting.class,
                    preemptible: waiting.class == TrafficClass::Batch,
                    preempting: false,
                    preempted_for: None,
                });
            }
            PlanAction::Wake { node, .. } => {
                let view = next.nodes.iter_mut().find(|n| &n.id == node).unwrap();
                view.phase = NodePhase::Waking;
                view.coming_for = Duration::ZERO;
                view.ready = false;
            }
            PlanAction::Preempt {
                call, place_for, ..
            } => {
                let active = next.active.iter_mut().find(|a| a.call == *call).unwrap();
                active.preempting = true;
                active.preempted_for = Some(*place_for);
            }
            PlanAction::Expire { call } | PlanAction::Unservable { call } => {
                take(&mut next, *call);
            }
        }
    }
    next
}

fn take(world: &mut World, call: CallId) -> Waiting {
    let index = world.waiting.iter().position(|w| w.call == call).unwrap();
    world.waiting.remove(index)
}

fn candidates<'a>(world: &'a World, model: &ModelId) -> Vec<&'a NodeView> {
    world
        .nodes
        .iter()
        .filter(|n| !n.maintenance && n.models.contains(model))
        .collect()
}

fn is_down(node: &NodeView) -> bool {
    matches!(
        node.phase,
        NodePhase::Off | NodePhase::ShuttingDown | NodePhase::Error { retry: true }
    )
}

/// Up without being ready, or out of reach, for less than a call waits before a
/// second node is woken.
fn soon_ready(node: &NodeView, limits: &ClassPolicy) -> bool {
    let up = match node.phase {
        NodePhase::Online => !node.ready,
        NodePhase::Unreachable => true,
        _ => false,
    };
    let after = limits.wake_extra_after_s.map(secs);
    up && after.is_none_or(|after| node.coming_for < after)
}

fn usable(node: &NodeView) -> bool {
    node.phase == NodePhase::Online && node.ready
}

fn rank(waiting: &Waiting, policy: &Policy) -> usize {
    match waiting.class {
        TrafficClass::Interactive => 0,
        TrafficClass::Agent => 1,
        TrafficClass::Batch if waiting.waited >= secs(policy.batch_promote_after_s) => 1,
        TrafficClass::Batch => 2,
        TrafficClass::System => 3,
    }
}

/// The model a node is busy with or has loaded.
fn held<'a>(world: &'a World, node: &'a NodeView) -> Option<&'a ModelId> {
    world
        .active
        .iter()
        .find(|a| a.node == node.id)
        .map(|a| &a.model)
        .or(node.loaded.as_ref())
}

/// The world must be one the planner may be given; guards the generator.
fn check_world(world: &World, models: &BTreeMap<ModelId, ModelSpec>) -> Result<(), TestCaseError> {
    let ids: BTreeSet<_> = world.nodes.iter().map(|n| &n.id).collect();
    prop_assert_eq!(ids.len(), world.nodes.len());
    let mut calls = BTreeSet::new();
    for call in world
        .waiting
        .iter()
        .map(|w| w.call)
        .chain(world.active.iter().map(|a| a.call))
    {
        prop_assert!(calls.insert(call), "call {:?} twice", call);
    }
    for node in &world.nodes {
        let running: Vec<_> = world.active.iter().filter(|a| a.node == node.id).collect();
        let models_in_use: BTreeSet<_> = running.iter().map(|a| &a.model).collect();
        prop_assert!(models_in_use.len() <= 1, "{:?}", node.id);
        if let Some(model) = models_in_use.iter().next() {
            prop_assert!(running.len() as u32 <= models[*model].slots);
            prop_assert!(node.models.contains(*model));
        }
    }
    Ok(())
}

/// Everything that must be true of the decisions on `world`.
fn check_plan(
    world: &World,
    models: &BTreeMap<ModelId, ModelSpec>,
    policy: &Policy,
    decisions: &[Decision],
) -> Result<(), TestCaseError> {
    let waiting = |call: CallId| world.waiting.iter().find(|w| w.call == call);
    let node = |id: &NodeId| world.nodes.iter().find(|n| &n.id == id);

    let mut decided = BTreeSet::new();
    let mut woken = BTreeSet::new();
    let mut preempted = BTreeSet::new();
    for decision in decisions {
        prop_assert!(
            !decision.reason.is_empty()
                && decision
                    .reason
                    .bytes()
                    .all(|b| b.is_ascii_lowercase() || b == b'_'),
            "reason {:?}",
            decision.reason
        );
        match &decision.action {
            PlanAction::Dispatch { call, node: id } => {
                let w = waiting(*call).expect("dispatch of a call that is not waiting");
                let n = node(id).expect("dispatch to a node that does not exist");
                prop_assert!(decided.insert(*call), "{:?} decided twice", call);
                prop_assert!(!n.maintenance, "dispatch to a node in maintenance");
                prop_assert!(usable(n), "dispatch to {:?} in {:?}", n.id, n.phase);
                prop_assert!(
                    n.models.contains(&w.model),
                    "dispatch to a node without the model"
                );
            }
            PlanAction::Wake { node: id, call } => {
                let w = waiting(*call).expect("wake for a call that is not waiting");
                let n = node(id).expect("wake of a node that does not exist");
                prop_assert!(w.class != TrafficClass::System, "system call wakes a node");
                prop_assert!(!n.maintenance, "wake of a node in maintenance");
                prop_assert!(n.calls_may_wake, "wake of a node calls may not wake");
                prop_assert!(
                    n.models.contains(&w.model),
                    "wake of a node without the model"
                );
                prop_assert!(is_down(n), "wake of a node in {:?}", n.phase);
                prop_assert!(woken.insert(id.clone()), "{:?} woken twice", id);
            }
            PlanAction::Preempt {
                call,
                node: id,
                place_for,
            } => {
                let a = world
                    .active
                    .iter()
                    .find(|a| a.call == *call)
                    .expect("preempt of a call that is not running");
                let n = node(id).expect("preempt on a node that does not exist");
                prop_assert_eq!(&a.node, id);
                prop_assert!(a.class == TrafficClass::Batch && a.preemptible && !a.preempting);
                prop_assert!(!n.maintenance && usable(n), "preempt on {:?}", n.id);
                prop_assert!(preempted.insert(*call), "{:?} preempted twice", call);
                let w = waiting(*place_for).expect("preempt for a call that is not waiting");
                prop_assert!(w.class == TrafficClass::Interactive);
                prop_assert!(n.models.contains(&w.model), "preempt on a useless node");
            }
            PlanAction::Expire { call } => {
                let w = waiting(*call).expect("expire of a call that is not waiting");
                prop_assert!(decided.insert(*call), "{:?} decided twice", call);
                prop_assert!(w.waited >= secs(class_policy(policy, w.class).max_wait_s));
            }
            PlanAction::Unservable { call } => {
                let w = waiting(*call).expect("refusal of a call that is not waiting");
                prop_assert!(decided.insert(*call), "{:?} decided twice", call);
                prop_assert!(w.waited < secs(class_policy(policy, w.class).max_wait_s));
                let nodes = candidates(world, &w.model);
                let failed = nodes
                    .iter()
                    .all(|n| n.phase == NodePhase::Error { retry: false });
                prop_assert!(
                    !models.contains_key(&w.model)
                        || nodes.is_empty()
                        || (w.class != TrafficClass::Batch && failed),
                    "{:?} refused though it can be served",
                    call
                );
            }
        }
    }

    // A call that has waited too long is expired; one nobody can serve is refused.
    for w in &world.waiting {
        let expired = w.waited >= secs(class_policy(policy, w.class).max_wait_s);
        let is_expired = decisions
            .iter()
            .any(|d| d.action == PlanAction::Expire { call: w.call });
        prop_assert_eq!(expired, is_expired, "expiry of {:?}", w.call);
        if expired {
            continue;
        }
        let nodes = candidates(world, &w.model);
        let hopeless = !models.contains_key(&w.model)
            || nodes.is_empty()
            || (w.class != TrafficClass::Batch
                && nodes
                    .iter()
                    .all(|n| n.phase == NodePhase::Error { retry: false }));
        let refused = decisions
            .iter()
            .any(|d| d.action == PlanAction::Unservable { call: w.call });
        prop_assert_eq!(hopeless, refused, "refusal of {:?}", w.call);
    }

    // After the decisions are carried out the nodes are within their limits.
    let after = apply(world, decisions);

    // A wake-up is for a call that is left waiting, and its reason is true of
    // the world it was decided in.
    for (index, decision) in decisions.iter().enumerate() {
        let PlanAction::Wake { call, .. } = &decision.action else {
            continue;
        };
        prop_assert!(
            !decided.contains(call),
            "{:?} woke a node and was decided",
            call
        );
        let w = waiting(*call).unwrap();
        let limits = class_policy(policy, w.class);
        let nodes = candidates(world, &w.model);
        let woken_before = decisions[..index].iter().any(|d| {
            matches!(&d.action, PlanAction::Wake { node, .. } if nodes.iter().any(|n| n.id == *node))
        });
        let online = nodes.iter().any(|n| n.phase == NodePhase::Online);
        let waking = nodes
            .iter()
            .filter(|n| n.phase == NodePhase::Waking)
            .count();
        let reached = |after_s: u64| w.waited >= secs(after_s);
        let reason = decision.reason;
        // Nobody has another node woken because of one that has just come up.
        prop_assert!(!nodes.iter().any(|n| soon_ready(n, limits)), "{reason}");
        match reason {
            "no_node_online" => prop_assert!(!online && waking == 0 && !woken_before, "{reason}"),
            "waited_long" => prop_assert!(
                waking == 0 && !woken_before && limits.wake_extra_after_s.is_some_and(reached),
                "{reason}"
            ),
            "queue_long" => {
                let queued = after.waiting.iter().filter(|x| x.class == w.class).count();
                prop_assert!(
                    waking == 0
                        && !woken_before
                        && limits.wake_extra_queue.is_some_and(|queue| queued >= queue),
                    "{reason}"
                );
            }
            // The only node on its way is late, and no other candidate is up.
            "node_late" => prop_assert!(
                waking == 1
                    && !online
                    && !woken_before
                    && nodes.iter().all(|n| n.phase != NodePhase::Waking
                        || n.coming_for >= secs(policy.wake_timeout_s / 2))
                    && limits.wake_extra_after_s.is_some_and(reached),
                "{reason}"
            ),
            other => prop_assert!(false, "unknown reason {other} for a wake-up"),
        }
    }
    // A call left with nothing up and nothing on its way has woken what it could:
    // a node it may not wake is no reason to leave another one off.
    for w in &after.waiting {
        let nodes = candidates(&after, &w.model);
        let limits = class_policy(policy, w.class);
        let coming = |n: &&NodeView| {
            matches!(n.phase, NodePhase::Online | NodePhase::Waking) || soon_ready(n, limits)
        };
        if w.class != TrafficClass::System && !nodes.iter().any(coming) {
            let left = nodes.iter().find(|n| is_down(n) && n.calls_may_wake);
            prop_assert!(left.is_none(), "{:?} wakes nothing: {:?}", w.call, left);
        }
    }
    for n in &after.nodes {
        let running: Vec<_> = after.active.iter().filter(|a| a.node == n.id).collect();
        let used: BTreeSet<_> = running.iter().map(|a| &a.model).collect();
        prop_assert!(used.len() <= 1, "{:?} runs {:?}", n.id, used);
        if let Some(model) = used.iter().next() {
            let slots = models[*model].slots;
            prop_assert!(
                running.len() as u32 <= slots,
                "{:?} has {} calls, {} slots",
                n.id,
                running.len(),
                slots
            );
        }
        if n.maintenance {
            prop_assert!(
                !decisions.iter().any(|d| matches!(&d.action,
                    PlanAction::Dispatch { node, .. } | PlanAction::Wake { node, .. } | PlanAction::Preempt { node, .. } if *node == n.id)),
                "action on {:?}, in maintenance",
                n.id
            );
        }
    }

    check_preemptions(world, &after, models, decisions)?;

    // A call that has waited `swap_after_s` is not overtaken: no call that
    // ranks like it or lower, and arrived after it, is sent to a node it could
    // take over after a swap, unless a usable candidate already holds its
    // model (then it waits for a slot there, which a swap elsewhere would not
    // shorten).
    let position = |call: CallId| world.waiting.iter().position(|w| w.call == call).unwrap();
    let order = |w: &Waiting| (rank(w, policy), position(w.call));
    for starved in &after.waiting {
        if starved.waited < secs(class_policy(policy, starved.class).swap_after_s) {
            continue;
        }
        let nodes = candidates(&after, &starved.model);
        if nodes
            .iter()
            .any(|n| usable(n) && held(&after, n) == Some(&starved.model))
        {
            continue;
        }
        for decision in decisions {
            let PlanAction::Dispatch { call, node: id } = &decision.action else {
                continue;
            };
            let overtaking = order(waiting(*call).unwrap()) > order(starved);
            prop_assert!(
                !(overtaking && nodes.iter().any(|n| n.id == *id)),
                "{:?}, waiting for {} s, is overtaken by {:?} on {:?}",
                starved.call,
                starved.waited.as_secs(),
                call,
                id
            );
        }
    }
    Ok(())
}

/// The preemptions of a plan give a place each to calls that are left waiting,
/// and nothing is interrupted that does not.
fn check_preemptions(
    world: &World,
    after: &World,
    models: &BTreeMap<ModelId, ModelSpec>,
    decisions: &[Decision],
) -> Result<(), TestCaseError> {
    // Node -> the calls it is interrupted for, and how many times.
    let mut on: BTreeMap<&NodeId, BTreeMap<CallId, usize>> = BTreeMap::new();
    for decision in decisions {
        if let PlanAction::Preempt {
            node, place_for, ..
        } = &decision.action
        {
            *on.entry(node).or_default().entry(*place_for).or_default() += 1;
        }
    }
    let mut served = BTreeSet::new();
    for (id, calls) in &on {
        let node = after.nodes.iter().find(|n| n.id == **id).unwrap();
        let running: Vec<_> = after.active.iter().filter(|a| a.node == **id).collect();
        let leaving = running.iter().filter(|a| a.preempting).count();
        let mut wanted = BTreeSet::new();
        for call in calls.keys() {
            let w = after.waiting.iter().find(|w| w.call == *call);
            prop_assert!(w.is_some(), "a preemption for {:?}, which starts", call);
            wanted.insert(&w.unwrap().model);
            prop_assert!(served.insert(*call), "{:?} has two nodes interrupted", call);
        }
        prop_assert_eq!(wanted.len(), 1, "{:?} is interrupted for {:?}", id, wanted);
        let model = *wanted.first().unwrap();
        if held(world, node) == Some(model) {
            // A place for each interactive call that waits for it, at most.
            let waiting = after
                .waiting
                .iter()
                .filter(|w| w.class == TrafficClass::Interactive && w.model == *model)
                .count();
            prop_assert!(leaving <= waiting.max(1) + already_leaving(world, id));
        } else {
            // All at once, or the node would not change model.
            prop_assert_eq!(leaving, running.len(), "{:?} is not emptied", id);
            prop_assert_eq!(calls.len(), 1, "{:?} is emptied more than once", id);
            prop_assert!(models[model].slots > 0);
        }
    }
    Ok(())
}

fn already_leaving(world: &World, node: &NodeId) -> usize {
    let on_it = world.active.iter().filter(|a| a.node == *node);
    on_it.filter(|a| a.preempting).count()
}

// --------------------------------------------------------- properties

proptest! {
    #![proptest_config(ProptestConfig::with_cases(1000))]

    #[test]
    fn the_generator_makes_consistent_worlds(gene in world_gene()) {
        let (world, models, _) = build(&gene);
        check_world(&world, &models)?;
    }

    #[test]
    fn decisions_are_consistent_and_keep_nodes_within_limits(gene in world_gene()) {
        let (world, models, policy) = build(&gene);
        let decisions = plan(&world, &models, &policy);
        check_plan(&world, &models, &policy, &decisions)?;
    }

    #[test]
    fn planning_is_deterministic(gene in world_gene()) {
        let (world, models, policy) = build(&gene);
        prop_assert_eq!(plan(&world, &models, &policy), plan(&world, &models, &policy));
    }

    /// The scheduler plans again after every event and every second. Once the
    /// decisions are carried out there is nothing more to do: no call is
    /// dispatched, expired or refused again, no node is woken and no call is
    /// interrupted.
    #[test]
    fn planning_again_does_nothing(gene in world_gene()) {
        let (world, models, policy) = build(&gene);
        let first = plan(&world, &models, &policy);
        let applied = apply(&world, &first);
        check_world(&applied, &models)?;
        let second = plan(&applied, &models, &policy);
        prop_assert!(second.is_empty(), "{:?}, then {:?}", first, second);
    }
}

// ----------------------------------------------------------- coverage

/// The calls that wait for a free place on a node that holds their model and
/// would take them: the plan has kept them out of it.
fn kept_out_of_a_free_place<'a>(
    after: &'a World,
    models: &BTreeMap<ModelId, ModelSpec>,
) -> Vec<(&'a Waiting, &'a NodeView)> {
    let mut kept = Vec::new();
    for w in &after.waiting {
        let Some(spec) = models.get(&w.model) else {
            continue;
        };
        for n in candidates(after, &w.model) {
            let running = after.active.iter().filter(|a| a.node == n.id).count();
            if usable(n) && held(after, n) == Some(&w.model) && (running as u32) < spec.slots {
                kept.push((w, n));
            }
        }
    }
    kept
}

/// The properties say nothing about worlds that never arise. Over a fixed set
/// of generated worlds, every kind of decision is made at least once, and
/// so are the two ways a place is kept from a call that could have it.
#[test]
fn the_generated_worlds_exercise_every_rule() {
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    let mut runner = TestRunner::deterministic();
    let strategy = world_gene();
    let mut seen: BTreeMap<&str, usize> = BTreeMap::new();
    for _ in 0..3000 {
        let gene = strategy.new_tree(&mut runner).unwrap().current();
        let (world, models, policy) = build(&gene);
        let decisions = plan(&world, &models, &policy);
        for reason in decisions.iter().map(|d| d.reason).collect::<BTreeSet<_>>() {
            *seen.entry(reason).or_default() += 1;
        }

        let after = apply(&world, &decisions);
        let left_off = after.waiting.iter().any(|w| {
            let nodes = candidates(&after, &w.model);
            w.class != TrafficClass::System
                && nodes.iter().any(|n| is_down(n) && !n.calls_may_wake)
                && nodes.iter().all(|n| is_down(n))
        });
        if left_off {
            *seen
                .entry("left waiting for a node it may not wake")
                .or_default() += 1;
        }
        for (kept, node) in kept_out_of_a_free_place(&after, &models) {
            // Only a starved call reserves a node, and only an interactive
            // call that waits for the node to be emptied holds it for itself.
            let wants_the_node = |w: &Waiting| candidates(&world, &w.model).contains(&node);
            let starved_for_it = world.waiting.iter().any(|w| {
                wants_the_node(w) && w.waited >= secs(class_policy(&policy, w.class).swap_after_s)
            });
            let interactive_for_it = after
                .waiting
                .iter()
                .any(|w| w.class == TrafficClass::Interactive && wants_the_node(w));
            if kept.class != TrafficClass::Interactive {
                if !interactive_for_it {
                    *seen.entry("kept out by a reservation").or_default() += 1;
                }
                if !starved_for_it {
                    *seen.entry("kept out for an interactive call").or_default() += 1;
                }
            }
        }
    }

    let expected = [
        "session_node",
        "model_loaded",
        "swap_model",
        "load_model",
        "no_node_online",
        "waited_long",
        "queue_long",
        "node_late",
        "interactive_needs_place",
        "max_wait_exceeded",
        "unknown_model",
        "no_node_for_model",
        "all_nodes_failed",
        "kept out by a reservation",
        "kept out for an interactive call",
        "left waiting for a node it may not wake",
    ];
    let never: Vec<_> = expected.iter().filter(|e| !seen.contains_key(*e)).collect();
    assert!(
        never.is_empty(),
        "never exercised: {never:?}; seen: {seen:?}"
    );
}

// ----------------------------------------------------------- progress

/// A call arriving at `at` seconds and running for `duration` once served.
#[derive(Debug, Clone)]
struct Arrival {
    at: u64,
    model: usize,
    class: TrafficClass,
    duration: u64,
}

/// A small cluster and the calls that come to it.
#[derive(Debug, Clone)]
struct Workload {
    /// Whether each node starts online, and which models it lists.
    nodes: Vec<(bool, Vec<bool>)>,
    slots: Vec<u32>,
    arrivals: Vec<Arrival>,
}

fn workload() -> impl Strategy<Value = Workload> {
    let class =
        prop_oneof![3 => Just(0usize), 3 => Just(1usize), 3 => Just(2usize), 1 => Just(3usize)];
    // Some calls outlast every wait: they are what a preemption has to cut.
    let duration = prop_oneof![5 => 1u64..30, 2 => 100u64..300];
    let arrival =
        (0u64..150, 0..MODELS, class, duration).prop_map(|(at, model, class, duration)| Arrival {
            at,
            model,
            class: CLASSES[class],
            duration,
        });
    (
        vec(
            (
                any::<bool>(),
                vec(prop_oneof![2 => Just(true), 1 => Just(false)], MODELS),
            ),
            1..=3,
        ),
        vec(1u32..=2, MODELS),
        vec(arrival, 1..=40),
    )
        .prop_map(|(mut nodes, slots, arrivals)| {
            // Every model is served somewhere.
            let count = nodes.len();
            for (index, (_, listed)) in nodes.iter_mut().enumerate() {
                for model in (index..MODELS).step_by(count) {
                    listed[model] = true;
                }
            }
            Workload {
                nodes,
                slots,
                arrivals,
            }
        })
}

/// Nothing expires, so that a call that never gets its turn is seen as such
/// instead of leaving through a deadline.
fn simulation_policy() -> Policy {
    let mut policy = tight_policy();
    for class in [
        &mut policy.interactive,
        &mut policy.agent,
        &mut policy.batch,
        &mut policy.system,
    ] {
        class.max_wait_s = 1_000_000;
    }
    policy
}

/// Seconds a node takes to come up once woken.
const WAKE_TICKS: u64 = 3;

#[derive(Debug, Clone)]
struct Job {
    call: CallId,
    model: usize,
    class: TrafficClass,
    arrived: u64,
    duration: u64,
    preemptions: u8,
}

struct Running {
    job: Job,
    node: usize,
    left: u64,
    /// The scheduler asked for it to stop, for this call: it leaves at the end
    /// of the second.
    leaving: Option<CallId>,
}

struct SimNode {
    phase: NodePhase,
    ready: bool,
    loaded: Option<ModelId>,
    wake_left: u64,
    models: Vec<bool>,
}

struct Outcome {
    /// Second of the first dispatch of each call.
    dispatched: BTreeMap<CallId, u64>,
    /// Calls still waiting when the simulation ended.
    waiting: Vec<Job>,
    preemptions: usize,
}

/// Plans every second, carries out the decisions, lets calls finish and nodes
/// come up, and checks the plan on the way. A call sent away by a preemption
/// goes back to the queue with its arrival and its count of interruptions.
fn simulate(load: &Workload, policy: &Policy) -> Result<Outcome, TestCaseError> {
    let models: BTreeMap<ModelId, ModelSpec> = (0..MODELS)
        .map(|index| {
            let spec = ModelSpec {
                id: model_id(index),
                upstream: None,
                slots: load.slots[index],
                home: None,
            };
            (spec.id.clone(), spec)
        })
        .collect();
    let mut nodes: Vec<SimNode> = load
        .nodes
        .iter()
        .map(|(online, listed)| SimNode {
            phase: if *online {
                NodePhase::Online
            } else {
                NodePhase::Off
            },
            ready: *online,
            loaded: None,
            wake_left: 0,
            models: listed.clone(),
        })
        .collect();

    let mut coming: Vec<Job> = load
        .arrivals
        .iter()
        .enumerate()
        .map(|(index, a)| Job {
            call: CallId(index as u64),
            model: a.model,
            class: a.class,
            arrived: a.at,
            duration: a.duration,
            preemptions: 0,
        })
        .collect();
    coming.sort_by_key(|job| (job.arrived, job.call));
    coming.reverse();
    // Everything could run one call after the other.
    let horizon = load.arrivals.iter().map(|a| a.at + a.duration).sum::<u64>() + 4000;

    let mut waiting: Vec<Job> = Vec::new();
    let mut running: Vec<Running> = Vec::new();
    let mut outcome = Outcome {
        dispatched: BTreeMap::new(),
        waiting: Vec::new(),
        preemptions: 0,
    };

    let mut tick = 0;
    while tick <= horizon {
        while coming.last().is_some_and(|job| job.arrived <= tick) {
            waiting.push(coming.pop().unwrap());
        }
        waiting.sort_by_key(|job| (job.arrived, job.call));

        // With nobody waiting nothing is decided: go on to the second before
        // the next arrival, the next end of a call or the next node coming up.
        if waiting.is_empty() {
            let next = [
                coming.last().map(|job| job.arrived - tick),
                running.iter().map(|run| run.left).min(),
                nodes
                    .iter()
                    .filter(|node| node.phase == NodePhase::Waking)
                    .map(|node| node.wake_left)
                    .min(),
            ]
            .into_iter()
            .flatten()
            .min();
            if let Some(skipped) = next.and_then(|n| n.checked_sub(1)).filter(|&n| n > 0) {
                for run in &mut running {
                    run.left -= skipped;
                }
                for node in nodes.iter_mut().filter(|n| n.phase == NodePhase::Waking) {
                    node.wake_left -= skipped;
                }
                tick += skipped;
            }
        }

        let world = World {
            nodes: nodes
                .iter()
                .enumerate()
                .map(|(index, node)| NodeView {
                    id: node_id(index),
                    phase: node.phase,
                    cause: None,
                    never_ready: 0,
                    calls_may_wake: true,
                    held_off_until: None,
                    coming_for: match node.phase {
                        NodePhase::Waking => secs(WAKE_TICKS - node.wake_left),
                        _ => Duration::ZERO,
                    },
                    ready: node.ready,
                    maintenance: false,
                    loaded: node.loaded.clone(),
                    models: (0..MODELS)
                        .filter(|&m| node.models[m])
                        .map(model_id)
                        .collect(),
                })
                .collect(),
            waiting: waiting
                .iter()
                .map(|job| Waiting {
                    call: job.call,
                    model: model_id(job.model),
                    class: job.class,
                    waited: secs(tick - job.arrived),
                    session_node: None,
                })
                .collect(),
            active: running
                .iter()
                .map(|run| Active {
                    call: run.job.call,
                    node: node_id(run.node),
                    model: model_id(run.job.model),
                    class: run.job.class,
                    preemptible: run.job.class == TrafficClass::Batch
                        && run.job.preemptions < policy.max_preemptions,
                    preempting: run.leaving.is_some(),
                    preempted_for: run.leaving,
                })
                .collect(),
        };
        check_world(&world, &models)?;
        let decisions = plan(&world, &models, policy);
        check_plan(&world, &models, policy, &decisions)?;

        let node_index = |id: &NodeId| world.nodes.iter().position(|n| &n.id == id).unwrap();
        for decision in &decisions {
            match &decision.action {
                PlanAction::Dispatch { call, node } => {
                    let at = waiting.iter().position(|job| job.call == *call).unwrap();
                    let job = waiting.remove(at);
                    let node = node_index(node);
                    nodes[node].loaded = Some(model_id(job.model));
                    outcome.dispatched.entry(job.call).or_insert(tick);
                    running.push(Running {
                        left: job.duration,
                        job,
                        node,
                        leaving: None,
                    });
                }
                PlanAction::Wake { node, .. } => {
                    let node = &mut nodes[node_index(node)];
                    node.phase = NodePhase::Waking;
                    node.ready = false;
                    node.wake_left = WAKE_TICKS;
                }
                PlanAction::Preempt {
                    call, place_for, ..
                } => {
                    let run = running.iter_mut().find(|r| r.job.call == *call).unwrap();
                    run.leaving = Some(*place_for);
                    outcome.preemptions += 1;
                }
                PlanAction::Expire { call } | PlanAction::Unservable { call } => {
                    prop_assert!(false, "{:?} left the queue unserved", call);
                }
            }
        }

        // The second goes by.
        for run in &mut running {
            run.left -= 1;
        }
        let (gone, kept): (Vec<_>, Vec<_>) = running
            .into_iter()
            .partition(|run| run.left == 0 || run.leaving.is_some());
        running = kept;
        for run in gone {
            if run.left > 0 {
                let mut job = run.job;
                job.preemptions += 1;
                waiting.push(job);
            }
        }
        for node in &mut nodes {
            if node.phase == NodePhase::Waking {
                node.wake_left -= 1;
                if node.wake_left == 0 {
                    node.phase = NodePhase::Online;
                    node.ready = true;
                    node.loaded = None;
                }
            }
        }

        let only_system_left = waiting.iter().all(|job| job.class == TrafficClass::System);
        if coming.is_empty() && running.is_empty() && only_system_left {
            break;
        }
        tick += 1;
    }
    outcome.waiting = waiting;
    Ok(outcome)
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(100))]

    /// Whatever arrives, every call that is not a system call is served in the
    /// end, and the plans met on the way are all sound. System calls never
    /// wake a node: one whose node stays off is left alone.
    #[test]
    fn every_call_is_served_in_the_end(load in workload()) {
        let outcome = simulate(&load, &simulation_policy())?;
        let starved: Vec<_> = outcome
            .waiting
            .iter()
            .filter(|job| job.class != TrafficClass::System)
            .collect();
        prop_assert!(starved.is_empty(), "never served: {:?}", starved);

        // Only interactive calls interrupt, and each needs at most the slots
        // of one model to be freed: more means the same places are freed
        // over and over, as when the calls sent away come straight back.
        let interactive = load
            .arrivals
            .iter()
            .filter(|a| a.class == TrafficClass::Interactive)
            .count();
        let most_slots = *load.slots.iter().max().unwrap() as usize;
        prop_assert!(
            outcome.preemptions <= interactive * most_slots,
            "{} preemptions for {} interactive calls",
            outcome.preemptions,
            interactive
        );
    }
}

/// Two batch calls fill the node with `m0` for a long time; an interactive
/// call arrives for `m1`. The node is emptied at once and the interactive call
/// has it a second later: the calls sent away do not come back in between, and
/// each is sent away once.
#[test]
fn a_node_is_emptied_for_an_interactive_call_without_taking_the_batch_back() {
    let batch = |at| Arrival {
        at,
        model: 0,
        class: TrafficClass::Batch,
        duration: 300,
    };
    let load = Workload {
        nodes: vec![(true, vec![true; MODELS])],
        slots: vec![2; MODELS],
        arrivals: vec![
            batch(0),
            batch(0),
            Arrival {
                at: 5,
                model: 1,
                class: TrafficClass::Interactive,
                duration: 3,
            },
        ],
    };
    let outcome = simulate(&load, &simulation_policy()).unwrap();
    let served = outcome.dispatched[&CallId(2)];
    assert!(served <= 5 + 1, "interactive call served at {served} s");
    assert_eq!(outcome.preemptions, 2);
    assert!(outcome.waiting.is_empty());
}

/// Two agents arrive every second and keep the one node busy with `m0`; a
/// batch call for `m1` arrives right after the first. Calls of its own rank
/// that came later do not get past it once it has waited long enough, so the
/// node is drained and given to it.
#[test]
fn a_stream_of_calls_does_not_hold_back_an_older_one() {
    let mut arrivals: Vec<Arrival> = (0..120)
        .map(|at| Arrival {
            at,
            model: 0,
            class: TrafficClass::Agent,
            duration: 6,
        })
        .collect();
    arrivals.push(Arrival {
        at: 1,
        model: 1,
        class: TrafficClass::Batch,
        duration: 3,
    });
    let load = Workload {
        nodes: vec![(true, vec![true; MODELS])],
        slots: vec![2; MODELS],
        arrivals,
    };
    let policy = simulation_policy();
    let outcome = simulate(&load, &policy).unwrap();
    let batch = CallId(120);
    let served = outcome.dispatched[&batch];
    // It waits for its own turn (the swap timer of batch), then for the node
    // to drain: at most the longest call running there.
    let bound = 1 + policy.batch.swap_after_s + 6 + 1;
    assert!(
        served <= bound,
        "batch call served at {served} s, after {bound} s"
    );
    assert!(outcome.waiting.is_empty());
}
