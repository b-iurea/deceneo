#![allow(clippy::unwrap_used, clippy::expect_used, reason = "tests")]

//! The ticket protocol, whatever the order of events.
//!
//! The scheduler is run one event at a time, and so are the holders of the
//! tickets, which follow the protocol like the proxy does but are polled only
//! when the test says so: they may look at their ticket long after several
//! things have happened to the call, and the scheduler may read what they
//! say just as late. Whatever has happened, once everybody has had a turn a
//! call that counts as running has an attempt behind it, and in the end no
//! place is taken and every call has its outcome.

use std::cell::{Cell, RefCell};
use std::future::{Future, poll_fn};
use std::io;
use std::pin::Pin;
use std::rc::Rc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::task::{Context, Poll, Waker};

use deceneo_proto::{
    ClientId, Hello, InferenceState, MacAddr, ManualClock, PROTOCOL_VERSION, TrafficClass,
};
use proptest::collection::vec;
use proptest::prelude::*;
use proptest::sample::Index;
use serde_json::json;

use super::*;
use crate::agent_link::{ConnectionId, LinkHandle};
use crate::store::Store;
use crate::wol::WakeSender;

const NODES: usize = 2;
const MODELS: usize = 2;
/// The hash of the client's key.
const KEY: &str = "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad";
const START: UnixMs = UnixMs(1_800_000_000_000);
/// More than a case can last, so that the calls of the latest are the latest.
const CASE: i64 = 1_000_000_000;

// What can happen.

#[derive(Debug, Clone)]
enum Op {
    Submit {
        class: u8,
        model: u8,
    },
    /// A holder gets a turn, and its engine does something, if it is reached.
    Turn(Index, Option<Engine>),
    /// A holder drops its ticket.
    Leave(Index),
    /// The scheduler reads this many of the messages of the tickets.
    Read(usize),
    Agent(u8, Agent),
    /// Only this many nodes are left in the configuration.
    Nodes(usize),
    /// The key of the client is accepted from now on, or is not.
    Key(bool),
    Time {
        seconds: u64,
    },
}

#[derive(Debug, Clone, Copy)]
enum Engine {
    /// It begins its answer, or ends the one it has begun.
    Answer,
    ServerError,
    Break,
    /// It ends the stream, whether or not it has begun its answer.
    Stop,
}

#[derive(Debug, Clone, Copy)]
enum Agent {
    Connect {
        new_boot: bool,
    },
    /// The machine starts again and is ready for calls.
    Restart,
    Ready(bool),
    ShuttingDown,
    ShutdownCancelled,
    Disconnect,
}

fn op() -> impl Strategy<Value = Op> {
    let engine = prop_oneof![
        4 => Just(Engine::Answer),
        1 => Just(Engine::ServerError),
        1 => Just(Engine::Break),
        1 => Just(Engine::Stop),
    ];
    let agent = prop_oneof![
        1 => any::<bool>().prop_map(|new_boot| Agent::Connect { new_boot }),
        4 => Just(Agent::Restart),
        4 => prop_oneof![5 => Just(true), 1 => Just(false)].prop_map(Agent::Ready),
        1 => Just(Agent::ShuttingDown),
        1 => Just(Agent::ShutdownCancelled),
        1 => Just(Agent::Disconnect),
    ];
    // Few calls that get many turns, or little happens to each.
    prop_oneof![
        3 => (prop_oneof![Just(0u8), Just(1), Just(2), Just(2)], 0..MODELS as u8)
            .prop_map(|(class, model)| Op::Submit { class, model }),
        8 => (any::<Index>(), prop::option::weighted(0.7, engine))
            .prop_map(|(holder, engine)| Op::Turn(holder, engine)),
        1 => any::<Index>().prop_map(Op::Leave),
        5 => (1usize..3).prop_map(Op::Read),
        4 => (0..NODES as u8, agent).prop_map(|(node, what)| Op::Agent(node, what)),
        1 => (0..=NODES).prop_map(Op::Nodes),
        1 => prop_oneof![1 => Just(false), 2 => Just(true)].prop_map(Op::Key),
        1 => prop_oneof![4 => 0u64..10, 1 => 100u64..400].prop_map(|seconds| Op::Time { seconds }),
    ]
}

// The holders.

/// What the test sees of a holder.
#[derive(Debug, Default)]
struct Seen {
    /// The node it has a request open to.
    upstream: Option<NodeId>,
    delivered: bool,
    /// What the engine is about to do.
    engine: Option<Engine>,
}

struct Holder {
    call: String,
    seen: Rc<RefCell<Seen>>,
    /// `None`: it is done, or has left.
    running: Option<Pin<Box<dyn Future<Output = ()>>>>,
}

impl Holder {
    fn new(call: String, ticket: Ticket) -> Self {
        let seen = Rc::default();
        Self {
            call,
            running: Some(Box::pin(hold(ticket, Rc::clone(&seen)))),
            seen,
        }
    }

    /// Runs until it has to wait for something.
    fn turn(&mut self) {
        let mut context = Context::from_waker(Waker::noop());
        if let Some(running) = &mut self.running
            && running.as_mut().poll(&mut context).is_ready()
        {
            self.running = None;
        }
    }
}

/// Serves a call as the proxy does, with an engine that obeys the test.
async fn hold(mut ticket: Ticket, seen: Rc<RefCell<Seen>>) {
    let engine = || {
        poll_fn(|_| {
            let what = seen.borrow_mut().engine.take();
            what.map_or(Poll::Pending, Poll::Ready)
        })
    };
    let drop_upstream = || seen.borrow_mut().upstream = None;
    // The latest attempt heard of. None is passed over in silence: what may be
    // missed is the `Go` of one that was taken back.
    let mut heard = 0;
    loop {
        let open = seen.borrow().upstream.is_some();
        let delivered = seen.borrow().delivered;
        let event = tokio::select! {
            biased;
            state = ticket.next() => Ok(state.expect("the scheduler does not stop")),
            what = engine(), if open => Err(what),
        };
        match event {
            Ok(WaitState::Failed(_)) => return drop_upstream(),
            Ok(WaitState::Go { attempt, node, .. }) => {
                assert!(!open, "sent again with an attempt still open");
                assert_eq!(attempt, heard + 1, "an attempt was passed over");
                heard = attempt;
                seen.borrow_mut().upstream = Some(node);
            }
            Ok(WaitState::TakenBack { attempt }) => {
                assert!(!delivered, "taken back after it was delivered");
                assert!(attempt == heard || attempt == heard + 1);
                heard = attempt;
                drop_upstream();
                ticket.release(Release::TakenBack);
            }
            Ok(state) => assert!(!open, "{state:?} with an attempt still open"),
            Err(Engine::Break) => {
                drop_upstream();
                if delivered {
                    return ticket.finish(Outcome::NodeLost, Usage::default());
                }
                ticket.release(Release::ConnectionFailed);
            }
            Err(Engine::Stop) => {
                drop_upstream();
                if delivered {
                    return ticket.finish(Outcome::AnswerCut, Usage::default());
                }
                ticket.release(Release::NoAnswer);
            }
            Err(_) if delivered => {
                drop_upstream();
                return ticket.finish(Outcome::Ok, Usage::default());
            }
            Err(Engine::ServerError) if ticket.node_paused().await => drop_upstream(),
            Err(_) => {
                if ticket.deliver().await {
                    seen.borrow_mut().delivered = true;
                } else {
                    drop_upstream();
                    ticket.release(Release::TakenBack);
                }
            }
        }
    }
}

// The scheduler among them.

struct NoWake;

impl WakeSender for NoWake {
    fn send(&self, _: MacAddr) -> io::Result<()> {
        Ok(())
    }
}

struct Sim {
    actor: Actor,
    clock: Arc<ManualClock>,
    holders: Vec<Holder>,
    /// The connection and the boot of each node.
    agents: Vec<(Option<ConnectionId>, u32)>,
    connections: u64,
    key_accepted: bool,
}

fn node_id(node: usize) -> NodeId {
    NodeId::new(format!("n{node}")).unwrap()
}

fn config(nodes: usize, enabled: bool) -> GatewayConfig {
    let nodes: Vec<_> = (0..nodes)
        .map(|node| {
            json!({
                "id": format!("n{node}"),
                "mac": format!("aa:bb:cc:dd:ee:0{node}"),
                "address": format!("203.0.113.{node}"),
                "llama_swap_url": "http://127.0.0.1:1",
                "models": ["m0", "m1"],
            })
        })
        .collect();
    let config = json!({
        "clients": [{"id": "client", "class": "agent", "key_sha256": KEY, "enabled": enabled}],
        "models": [{"id": "m0"}, {"id": "m1", "slots": 2}],
        "nodes": nodes,
    });
    serde_json::from_value(config).unwrap()
}

impl Sim {
    fn new(store: &Store, start: UnixMs, nodes: usize) -> Self {
        let clock = Arc::new(ManualClock::new(start));
        let deps = SchedulerDeps {
            store: store.clone(),
            wake: Arc::new(NoWake),
            clock: clock.clone(),
        };
        let config = watch::channel(Arc::new(config(nodes, true))).0;
        // Their other ends are not used: events are handed over directly.
        let (requests, links) = (mpsc::channel(1).1, mpsc::channel(1).1);
        let options = SchedulerOptions::default();
        let mut sim = Self {
            actor: Actor::new(requests, links, config, deps, options, Vec::new()),
            clock,
            holders: Vec::new(),
            agents: vec![(None, 0); nodes],
            connections: 0,
            key_accepted: true,
        };
        for node in 0..nodes {
            sim.agent(node, Agent::Connect { new_boot: false });
            sim.agent(node, Agent::Ready(true));
        }
        sim
    }

    fn apply(&mut self, op: Op) {
        match op {
            Op::Submit { class, model } => self.submit(class, model),
            Op::Turn(holder, engine) => {
                if let Some(holder) = self.pick(holder) {
                    holder.seen.borrow_mut().engine = engine;
                    holder.turn();
                    // What the engine did not get to do, it does not do later.
                    holder.seen.borrow_mut().engine = None;
                }
            }
            Op::Leave(holder) => {
                if let Some(holder) = self.pick(holder) {
                    holder.seen.borrow_mut().upstream = None;
                    holder.running = None;
                }
            }
            Op::Read(count) => {
                for _ in 0..count {
                    self.read();
                }
            }
            Op::Agent(node, what) => self.agent(usize::from(node), what),
            Op::Nodes(count) => {
                // The agents of the nodes that go are sent away.
                self.agents.resize(count, (None, 0));
                self.configure();
            }
            Op::Key(accepted) => {
                self.key_accepted = accepted;
                self.configure();
            }
            Op::Time { seconds } => self.pass(seconds),
        }
    }

    fn pick(&mut self, holder: Index) -> Option<&mut Holder> {
        let mut there: Vec<_> = self.holders.iter_mut().collect();
        there.retain(|holder| holder.running.is_some());
        (!there.is_empty()).then(|| there.swap_remove(holder.index(there.len())))
    }

    fn submit(&mut self, class: u8, model: u8) {
        static NEXT: AtomicU64 = AtomicU64::new(0);
        let id = format!("call-{}", NEXT.fetch_add(1, Ordering::Relaxed));
        let class = match class {
            0 => TrafficClass::Interactive,
            1 => TrafficClass::Agent,
            _ => TrafficClass::Batch,
        };
        let request = CallRequest {
            id: id.clone(),
            client: ClientId::new("client").unwrap(),
            key_sha256: KEY.to_owned(),
            class,
            model: ModelId::new(format!("m{model}")).unwrap(),
            requested: "m".to_owned(),
            path: "/".to_owned(),
            received_at: self.actor.now(),
        };
        let (reply, mut answer) = oneshot::channel();
        let submit = Request::Submit(request, reply);
        self.actor.handle(Event::Request(submit));
        let ticket = answer.try_recv().unwrap();
        assert_eq!(ticket.is_ok(), self.key_accepted);
        if let Ok(ticket) = ticket {
            self.holders.push(Holder::new(id, ticket));
        }
    }

    /// The scheduler reads one message of the tickets, if there is one.
    fn read(&mut self) -> bool {
        let Ok((call, message)) = self.actor.tickets.try_recv() else {
            return false;
        };
        self.actor.handle(Event::Ticket(call, message));
        true
    }

    fn agent(&mut self, index: usize, what: Agent) {
        if let Agent::Restart = what {
            self.agent(index, Agent::Connect { new_boot: true });
            return self.agent(index, Agent::Ready(true));
        }
        let node = node_id(index);
        // The world may have fewer.
        let Some((connection, boot)) = self.agents.get_mut(index) else {
            return;
        };
        if let Agent::Connect { new_boot } = what {
            *boot += u32::from(new_boot);
            self.connections += 1;
            *connection = Some(ConnectionId(self.connections));
        }
        let Some(current) = *connection else {
            return;
        };
        let boot_id = format!("boot-{boot}");
        let message = match what {
            Agent::Connect { .. } | Agent::Restart => {
                let hello = Hello {
                    protocol_version: PROTOCOL_VERSION,
                    node_id: node.clone(),
                    boot_id,
                    agent_version: "0".to_owned(),
                    hostname: "h".to_owned(),
                };
                return self.actor.handle(Event::Link(LinkEvent::Connected {
                    node,
                    connection: current,
                    hello,
                    link: LinkHandle::detached(),
                }));
            }
            Agent::Disconnect => {
                *connection = None;
                return self.actor.handle(Event::Link(LinkEvent::Disconnected {
                    node,
                    connection: current,
                    boot_id,
                }));
            }
            Agent::Ready(ready) => AgentMessage::Inference(InferenceState {
                ready,
                models: Vec::new(),
                in_flight: 0,
            }),
            Agent::ShuttingDown => AgentMessage::ShuttingDown {
                reason: "idle".to_owned(),
            },
            Agent::ShutdownCancelled => AgentMessage::ShutdownCancelled,
        };
        self.actor.handle(Event::Link(LinkEvent::Message {
            node,
            connection: current,
            message,
        }));
    }

    fn configure(&mut self) {
        let config = config(self.agents.len(), self.key_accepted);
        let replace = Request::ReplaceConfig(Box::new(config), oneshot::channel().0);
        self.actor.handle(Event::Request(replace));
    }

    fn pass(&mut self, seconds: u64) {
        self.clock.advance(Duration::from_secs(seconds));
        self.actor.handle(Event::Tick);
    }

    /// Everybody gets a turn until nobody has anything to say.
    fn quiet(&mut self) -> Result<(), TestCaseError> {
        for _ in 0..1000 {
            self.holders.iter_mut().for_each(Holder::turn);
            if !self.read() {
                return Ok(());
            }
            while self.read() {}
        }
        Err(TestCaseError::fail("they never stop talking"))
    }

    /// The two sides mean the same thing by where each call is.
    fn agree(&self) -> Result<(), TestCaseError> {
        let world = self.actor.world(self.actor.now());
        prop_assert!(self.key_accepted || world.waiting.is_empty());
        let call = |id: &CallId| self.actor.calls[id].record.id.clone();
        for active in &world.active {
            let id = call(&active.call);
            let holder = self.holders.iter().find(|holder| holder.call == id);
            let upstream = holder.unwrap().seen.borrow().upstream.clone();
            prop_assert_eq!(
                upstream.as_ref(),
                Some(&active.node),
                "no attempt: {:?}",
                active
            );
        }
        for holder in &self.holders {
            let waiting = world.waiting.iter().any(|w| call(&w.call) == holder.call);
            let active = world.active.iter().any(|a| call(&a.call) == holder.call);
            let there = holder.running.is_some();
            prop_assert_eq!(waiting || active, there, "{} is nowhere", holder.call);
            let open = holder.seen.borrow().upstream.is_some();
            prop_assert_eq!(active, open, "{} is not running", holder.call);
        }
        Ok(())
    }

    /// Lets everything come to its end: engines answer, and what is not
    /// served in time expires.
    fn end(&mut self, nodes_return: bool) -> Result<(), TestCaseError> {
        for node in 0..self.agents.len() {
            if nodes_return {
                self.agent(node, Agent::Connect { new_boot: false });
                self.agent(node, Agent::Ready(true));
            }
        }
        for _ in 0..4 * self.holders.len() {
            for holder in &mut self.holders {
                if holder.seen.borrow().upstream.is_some() {
                    holder.seen.borrow_mut().engine = Some(Engine::Answer);
                }
            }
            self.quiet()?;
            self.agree()?;
            self.pass(3);
        }
        // More than any class may wait.
        self.pass(100_000);
        self.quiet()?;
        for holder in &self.holders {
            prop_assert!(holder.running.is_none(), "{} never ends", holder.call);
        }
        let world = self.actor.world(self.actor.now());
        prop_assert_eq!((world.waiting, world.active), (vec![], vec![]));
        prop_assert!(self.actor.calls.is_empty());
        Ok(())
    }
}

#[test]
fn ticket_protocol_leaves_nothing_behind() {
    let dir = std::env::temp_dir().join(format!("deceneo-protocol-test-{}", std::process::id()));
    std::fs::create_dir_all(&dir).unwrap();
    let store = Store::open(&dir.join("deceneo.db")).unwrap();
    let runtime = tokio::runtime::Builder::new_current_thread()
        .build()
        .unwrap();
    let cases = Cell::new(0);
    let property = |(nodes, ops, nodes_return): (usize, Vec<Op>, bool)| {
        cases.set(cases.get() + 1);
        let mut sim = Sim::new(&store, UnixMs(START.0 + cases.get() * CASE), nodes);
        for op in ops {
            sim.apply(op);
        }
        sim.quiet()?;
        sim.agree()?;
        sim.end(nodes_return)?;
        // The database agrees: these are the calls of this case, all over.
        let records = store.recent_calls(sim.holders.len());
        let mut records = runtime.block_on(records).unwrap();
        records.reverse();
        let ids = |records: &[CallRecord]| -> Vec<String> {
            records.iter().map(|record| record.id.clone()).collect()
        };
        let all: Vec<_> = sim
            .holders
            .iter()
            .map(|holder| holder.call.clone())
            .collect();
        prop_assert_eq!(ids(&records), all);
        records.retain(|record| record.outcome == Outcome::Pending);
        prop_assert_eq!(ids(&records), Vec::<String>::new());
        Ok(())
    };
    let config = ProptestConfig {
        source_file: Some(file!()),
        ..ProptestConfig::with_cases(300)
    };
    let result = proptest::test_runner::TestRunner::new(config)
        .run(&(1..=NODES, vec(op(), 0..60), any::<bool>()), property);
    drop(store);
    let _ = std::fs::remove_dir_all(&dir);
    if let Err(error) = result {
        panic!("{error}");
    }
}
