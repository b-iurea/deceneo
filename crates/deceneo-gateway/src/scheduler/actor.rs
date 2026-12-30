//! The task behind [`SchedulerHandle`](super::SchedulerHandle).

#[cfg(test)]
mod tests;

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::Duration;

use deceneo_proto::{
    Action, AgentMessage, CommandStatus, GatewayConfig, GatewayMessage, ModelId, ModelSpec, NodeId,
    SignedCommand, UnixMs,
};
use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::MissedTickBehavior;

use super::call::Call;
use super::commands::{self, Commands};
use super::node::{Machine, Node, Outside};
use super::ticket::{Release, Ticket, TicketMessage, WaitFailure, WaitState};
use super::{CallRequest, ControlError, SchedulerDeps, SchedulerOptions, Snapshot, SubmitError};
use crate::agent_link::LinkEvent;
use crate::auth::owner;
use crate::routing::{
    CallId, Decision, NodePhase, NodeView, PlanAction, World, class_policy, plan,
};
use crate::store::{CallRecord, NodeSession, Outcome};
use crate::usage::Usage;

/// What a client is told to wait when the queue is full. Places free up as
/// calls end, which no one can foresee: long enough not to be hammered.
const RETRY_AFTER_S: u64 = 10;

/// Agent events taken before a message of another kind, at most.
const LINK_EVENTS_FIRST: usize = 64;

pub(super) enum Request {
    Submit(CallRequest, oneshot::Sender<Result<Ticket, SubmitError>>),
    Snapshot(oneshot::Sender<Snapshot>),
    Wake {
        node: NodeId,
        reason: String,
        reply: oneshot::Sender<Result<(), ControlError>>,
    },
    KeepAwake {
        node: NodeId,
        reason: String,
        until: UnixMs,
        reply: oneshot::Sender<Result<NodePhase, ControlError>>,
    },
    CancelKeepAwake {
        node: NodeId,
        reply: oneshot::Sender<Result<NodePhase, ControlError>>,
    },
    Deliver {
        node: NodeId,
        cmd: SignedCommand,
        reply: oneshot::Sender<Result<(), ControlError>>,
    },
    /// Already validated.
    ReplaceConfig(Box<GatewayConfig>, oneshot::Sender<()>),
    TurnAway(oneshot::Sender<()>),
    Abandon(oneshot::Sender<()>),
    Finish(oneshot::Sender<()>),
}

enum Event {
    Request(Request),
    Ticket(CallId, TicketMessage),
    Link(LinkEvent),
    Tick,
}

pub(super) struct Actor {
    requests: mpsc::Receiver<Request>,
    links: mpsc::Receiver<LinkEvent>,
    /// What the tickets say. The sender is the one they are given.
    tickets: mpsc::UnboundedReceiver<(CallId, TicketMessage)>,
    tickets_tx: mpsc::UnboundedSender<(CallId, TicketMessage)>,

    config: Arc<GatewayConfig>,
    published: watch::Sender<Arc<GatewayConfig>>,
    models: BTreeMap<ModelId, ModelSpec>,
    /// In configuration order.
    nodes: Vec<Node>,
    /// The nodes not among them whose agents have been sent away since the
    /// configuration changed: those are in the log already.
    sent_away: BTreeSet<NodeId>,
    /// In order of arrival, which is that of their ids.
    calls: BTreeMap<CallId, Call>,
    last_call: u64,
    commands: Commands,
    /// The gateway is stopping: nothing that waits will be served.
    stopping: bool,
    out: Outside,
}

impl Actor {
    pub(super) fn new(
        requests: mpsc::Receiver<Request>,
        links: mpsc::Receiver<LinkEvent>,
        published: watch::Sender<Arc<GatewayConfig>>,
        deps: SchedulerDeps,
        options: SchedulerOptions,
        open_sessions: Vec<NodeSession>,
    ) -> Self {
        let (tickets_tx, tickets) = mpsc::unbounded_channel();
        let config = Arc::clone(&published.borrow());
        let mut actor = Self {
            requests,
            links,
            tickets,
            tickets_tx,
            models: models(&config),
            nodes: Vec::new(),
            sent_away: BTreeSet::new(),
            calls: BTreeMap::new(),
            last_call: 0,
            commands: Commands::default(),
            stopping: false,
            config,
            published,
            out: Outside { deps, options },
        };
        let names = names(&actor.config);
        actor.nodes = (actor.config.nodes.iter())
            .map(|spec| Node::new(spec.clone(), &actor.config.policy, names.clone()))
            .collect();
        actor.adopt(open_sessions);
        actor
    }

    /// Takes over the sessions the previous run left open, newest first. Only
    /// the newest of a node can be true.
    fn adopt(&mut self, open_sessions: Vec<NodeSession>) {
        let now = self.now();
        for session in open_sessions {
            match node_mut(&mut self.nodes, &session.node) {
                Some(node) if !node.has_session() => node.adopt_session(session.id, now),
                _ => {
                    let store = &self.out.deps.store;
                    store.close_session(session.id, now, "gateway_restarted", None);
                }
            }
        }
    }

    fn now(&self) -> UnixMs {
        self.out.deps.clock.now()
    }

    pub(super) async fn run(mut self) {
        // An interval of zero is not allowed.
        let period = self.out.options.tick.max(Duration::from_millis(1));
        let mut tick = tokio::time::interval(period);
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            let event = tokio::select! {
                request = self.requests.recv() => match request {
                    Some(Request::Finish(reply)) => {
                        // Whoever waits must find the store let go of.
                        drop(self);
                        let _ = reply.send(());
                        return;
                    }
                    Some(request) => Event::Request(request),
                    // Nobody can ask for anything any more.
                    None => return,
                },
                // The other two never close before `requests` does.
                Some((call, message)) = self.tickets.recv() => Event::Ticket(call, message),
                Some(event) = self.links.recv() => Event::Link(event),
                _ = tick.tick() => Event::Tick,
            };
            self.handle(event);
        }
    }

    /// Takes in one event and does everything that follows from it. There is
    /// nothing to wait for in here.
    fn handle(&mut self, event: Event) {
        let now = self.now();
        match event {
            Event::Link(event) => self.link_event(event, now),
            Event::Request(request) => {
                self.hear_agents(now);
                self.request(request, now);
            }
            Event::Ticket(call, message) => {
                self.hear_agents(now);
                self.ticket_message(call, message, now);
            }
            Event::Tick => self.tick(now),
        }
        for node in &mut self.nodes {
            node.settle(now, &self.out);
        }
        if self.stopping {
            self.dismiss(Call::is_waiting, now);
        } else {
            self.refuse(now);
            self.plan(now);
        }
    }

    // What arrives.

    /// What the agents have already said comes first: a refusal is judged by
    /// whether the node has announced a shutdown.
    fn hear_agents(&mut self, now: UnixMs) {
        for _ in 0..LINK_EVENTS_FIRST {
            let Ok(event) = self.links.try_recv() else {
                return;
            };
            self.link_event(event, now);
        }
    }

    fn link_event(&mut self, event: LinkEvent, now: UnixMs) {
        let out = &self.out;
        match event {
            LinkEvent::Connected {
                node: id,
                connection,
                hello,
                link,
            } => {
                let Some(node) = node_mut(&mut self.nodes, &id) else {
                    if self.sent_away.insert(id.clone()) {
                        tracing::warn!(node = %id, "the agent of a node that is not in the configuration was sent away");
                    }
                    link.send_away();
                    return;
                };
                tracing::info!(node = %id, connection = connection.0, boot_id = %hello.boot_id, "agent connected");
                if node.connected(connection, hello, link, now, out) == Machine::Down {
                    self.machine_down(&id, now);
                }
            }
            LinkEvent::Message {
                node: id,
                connection,
                message,
            } => {
                let node = node_mut(&mut self.nodes, &id);
                let Some(node) = node.filter(|node| node.listens_to(connection)) else {
                    return;
                };
                match message {
                    AgentMessage::Inference(state) => node.inference(state, now, out),
                    AgentMessage::ShuttingDown { reason } => node.shutting_down(reason, now, out),
                    AgentMessage::ShutdownCancelled => node.shutdown_cancelled(now, out),
                    AgentMessage::Telemetry(sample) => {
                        out.deps.store.record_telemetry(&id, now, &sample);
                    }
                    AgentMessage::CommandUpdate(update) => {
                        if self.commands.is_shutdown(&update.command_id, &id) {
                            let given_up = [CommandStatus::Failed, CommandStatus::Rejected];
                            node.shutdown_goes_on(!given_up.contains(&update.status), now, out);
                        }
                        self.commands.updated(update, &id, now, &out.deps.store);
                    }
                    // The link takes care of silence; a second hello never
                    // gets here.
                    AgentMessage::Heartbeat { .. } | AgentMessage::Hello(_) => {}
                }
            }
            LinkEvent::Disconnected {
                node: id,
                connection,
                ..
            } => {
                let node = node_mut(&mut self.nodes, &id);
                let Some(node) = node.filter(|node| node.listens_to(connection)) else {
                    return;
                };
                if node.disconnected(now, out) == Machine::Down {
                    self.machine_down(&id, now);
                }
            }
        }
    }

    fn request(&mut self, request: Request, now: UnixMs) {
        // Whoever asked may have stopped waiting: then nobody reads the reply.
        match request {
            Request::Submit(call, reply) => {
                // A ticket nobody takes is dropped, which withdraws the call.
                let _ = reply.send(self.submit(call, now));
            }
            Request::Snapshot(reply) => {
                let world = self.world(now);
                let _ = reply.send(Snapshot {
                    nodes: world.nodes,
                    waiting: world.waiting,
                    active: world.active,
                });
            }
            Request::Wake {
                node,
                reason,
                reply,
            } => {
                let result = self
                    .known(&node)
                    .map(|(node, out)| node.wake_for_operator(&reason, now, out));
                let _ = reply.send(result);
            }
            Request::KeepAwake {
                node,
                reason,
                until,
                reply,
            } => {
                let result = self.known(&node);
                let result = result.and_then(|(node, _)| node.keep_awake(reason, until));
                let _ = reply.send(result);
            }
            Request::CancelKeepAwake { node, reply } => {
                let result = self.known(&node);
                let result = result.and_then(|(node, _)| node.cancel_keep_awake());
                let _ = reply.send(result);
            }
            Request::Deliver { node, cmd, reply } => {
                let _ = reply.send(self.deliver_command(&node, cmd, now));
            }
            Request::ReplaceConfig(config, reply) => {
                self.replace_config(*config, now);
                let _ = reply.send(());
            }
            Request::TurnAway(reply) => {
                self.stopping = true;
                self.dismiss(Call::is_waiting, now);
                let _ = reply.send(());
            }
            Request::Abandon(reply) => {
                self.stopping = true;
                self.dismiss(|_| true, now);
                let _ = reply.send(());
            }
            // The main loop does not pass it on.
            Request::Finish(_) => {}
        }
    }

    fn known(&mut self, id: &NodeId) -> Result<(&mut Node, &Outside), ControlError> {
        let node = node_mut(&mut self.nodes, id).ok_or(ControlError::UnknownNode)?;
        Ok((node, &self.out))
    }

    fn submit(&mut self, request: CallRequest, now: UnixMs) -> Result<Ticket, SubmitError> {
        if self.stopping {
            return Err(SubmitError::Stopped);
        }
        // It was read under the configuration of when it began to arrive.
        owner(&request.key_sha256, &self.config.clients).map_err(SubmitError::KeyRefused)?;
        let limits = class_policy(&self.config.policy, request.class);
        let queued = self
            .calls
            .values()
            .filter(|call| call.is_waiting() && call.record.class == request.class)
            .count();
        if queued >= limits.max_queue {
            return Err(SubmitError::QueueFull {
                retry_after_s: RETRY_AFTER_S,
            });
        }
        let record = CallRecord {
            id: request.id,
            client: request.client,
            class: request.class,
            requested: request.requested,
            model: request.model,
            node: None,
            path: request.path,
            received_at: request.received_at,
            dispatched_at: None,
            first_byte_at: None,
            finished_at: None,
            cold_start: false,
            preemptions: 0,
            tokens_in: None,
            tokens_cached: None,
            tokens_out: None,
            outcome: Outcome::Pending,
        };
        self.out.deps.store.record_call(record.clone());
        self.last_call += 1;
        let id = CallId(self.last_call);
        let (call, events) = Call::new(record, request.key_sha256, now);
        self.calls.insert(id, call);
        Ok(Ticket::new(id, events, self.tickets_tx.clone()))
    }

    fn deliver_command(
        &mut self,
        id: &NodeId,
        cmd: SignedCommand,
        now: UnixMs,
    ) -> Result<(), ControlError> {
        let command = commands::open(&cmd);
        let (node, out) = self.known(id)?;
        node.send(GatewayMessage::Command(cmd))?;
        let Some(command) = command else {
            tracing::warn!(node = %id, "a command that cannot be read was forwarded, not recorded");
            return Ok(());
        };
        if matches!(command.action, Action::Shutdown { .. }) {
            node.shutdown_ordered(now, out);
        }
        self.commands
            .delivered(command, id, now, &self.out.deps.store);
        Ok(())
    }

    fn ticket_message(&mut self, id: CallId, message: TicketMessage, now: UnixMs) {
        // A call that has ended has nothing more to say: a question about it
        // gets no answer, which the ticket reads as a no.
        let Some(call) = self.calls.get_mut(&id) else {
            return;
        };
        match message {
            TicketMessage::Deliver(attempt, reply) => {
                let _ = reply.send(call.is_on(attempt) && call.deliver(now));
            }
            TicketMessage::NodePaused(attempt, reply) => {
                let node = call.node().and_then(|id| node_mut(&mut self.nodes, id));
                let leaving = node.is_none_or(|node| !node.is_online());
                // Its answer is not for the client, whether or not the call
                // may be tried again.
                let _ = reply.send(leaving);
                if leaving {
                    self.attempt_over(id, attempt, Release::TakenBack, now);
                }
            }
            TicketMessage::Released(attempt, why) => {
                if matches!(why, Release::ConnectionFailed | Release::NoAnswer)
                    && call.is_on(attempt)
                {
                    self.node_failed(id, now);
                }
                self.attempt_over(id, attempt, why, now);
            }
            TicketMessage::Finished(outcome, usage) => {
                // Too late for this call, not for those that wait.
                if matches!(outcome, Outcome::AnswerCut | Outcome::NodeLost) {
                    self.node_failed(id, now);
                }
                self.end(id, outcome, usage, None, now);
            }
            TicketMessage::Refused(usage) => {
                self.end(id, Outcome::AnswerCut, usage, None, now);
            }
        }
    }

    /// The node has let the call down.
    fn node_failed(&mut self, id: CallId, now: UnixMs) {
        let node = self.calls.get(&id).and_then(Call::node);
        if let Some(node) = node.and_then(|id| node_mut(&mut self.nodes, id)) {
            node.failed(now);
        }
    }

    /// Nothing of the attempt is left at the node: the call goes back to the
    /// queue, or ends if it may not be tried again. The proxy can say so
    /// twice, and the call may be on its next attempt by then.
    fn attempt_over(&mut self, id: CallId, attempt: u64, why: Release, now: UnixMs) {
        if let Some(call) = self.calls.get_mut(&id)
            && call.is_on(attempt)
            && !call.release(now)
        {
            let (outcome, failure) = match why {
                Release::NoAnswer => (Outcome::AnswerCut, WaitFailure::NoAnswer),
                Release::TakenBack | Release::ConnectionFailed => {
                    (Outcome::NodeLost, WaitFailure::NodeLost)
                }
            };
            self.fail(id, outcome, failure, now);
        }
    }

    fn tick(&mut self, now: UnixMs) {
        for call in self.calls.values_mut() {
            call.follow_clock(now);
        }
        let mut down = Vec::new();
        for node in &mut self.nodes {
            if node.tick(now, &self.out) == Machine::Down {
                down.push(node.id().clone());
            }
        }
        for id in down {
            self.machine_down(&id, now);
        }
    }

    // Changes of the world.

    fn replace_config(&mut self, config: GatewayConfig, now: UnixMs) {
        let config = Arc::new(config);
        let names = names(&config);
        let mut before = std::mem::take(&mut self.nodes);
        for spec in &config.nodes {
            let node = take_node(&mut before, &spec.id)
                .map(|mut node| {
                    node.reconfigure(spec.clone(), &config.policy, names.clone());
                    node
                })
                .unwrap_or_else(|| Node::new(spec.clone(), &config.policy, names.clone()));
            self.nodes.push(node);
        }
        // The calls running on them go on, and end with their connection.
        for node in before {
            tracing::info!(node = %node.id(), "node removed from the configuration");
            node.retire(now, &self.out);
        }
        for call in self.calls.values_mut() {
            call.check_key(&config.clients);
        }
        self.sent_away.clear();
        self.models = models(&config);
        self.config = Arc::clone(&config);
        self.published.send_replace(config);
    }

    /// Whatever was running on the node is lost.
    fn machine_down(&mut self, node: &NodeId, now: UnixMs) {
        let mut lost = Vec::new();
        for (id, call) in &mut self.calls {
            if call.node() == Some(node) && !call.lose_node() {
                lost.push(*id);
            }
        }
        for id in lost {
            self.fail(id, Outcome::NodeLost, WaitFailure::NodeLost, now);
        }
    }

    /// Ends a call for a reason the proxy does not know yet.
    fn fail(&mut self, id: CallId, outcome: Outcome, failure: WaitFailure, now: UnixMs) {
        self.end(id, outcome, Usage::default(), Some(failure), now);
    }

    /// Ends the calls the gateway will not serve because it is stopping.
    fn dismiss(&mut self, which: impl Fn(&Call) -> bool, now: UnixMs) {
        let calls = self.calls.iter().filter(|(_, call)| which(call));
        let calls: Vec<CallId> = calls.map(|(id, _)| *id).collect();
        for id in calls {
            self.fail(id, Outcome::GatewayRestarted, WaitFailure::Stopping, now);
        }
    }

    /// Ends the calls that wait with a key that is not accepted any more, also
    /// those that were running when it was taken away and have come back.
    fn refuse(&mut self, now: UnixMs) {
        let waiting = self.calls.iter().filter(|(_, call)| call.is_waiting());
        let refused: Vec<_> = waiting
            .filter_map(|(id, call)| Some((*id, call.refused?)))
            .collect();
        for (id, error) in refused {
            let failure = WaitFailure::KeyRefused(error);
            self.fail(id, Outcome::Unservable, failure, now);
        }
    }

    /// The one way out for a call.
    fn end(
        &mut self,
        id: CallId,
        outcome: Outcome,
        usage: Usage,
        failure: Option<WaitFailure>,
        now: UnixMs,
    ) {
        let Some(call) = self.calls.remove(&id) else {
            return;
        };
        let record = call.end(outcome, usage, failure, now);
        tracing::info!(call = %record.id, ?outcome, ?failure, "call ended");
        self.out.deps.store.update_call(record);
    }

    // The plan.

    fn views(&self, now: UnixMs) -> Vec<NodeView> {
        self.nodes
            .iter()
            .map(|node| node.view(now, &self.out.options))
            .collect()
    }

    fn world(&self, now: UnixMs) -> World {
        let max_preemptions = self.config.policy.max_preemptions;
        World {
            nodes: self.views(now),
            waiting: self
                .calls
                .iter()
                .filter_map(|(id, call)| call.as_waiting(*id, now))
                .collect(),
            active: self
                .calls
                .iter()
                .filter_map(|(id, call)| call.as_active(*id, max_preemptions))
                .collect(),
        }
    }

    fn plan(&mut self, now: UnixMs) {
        let world = self.world(now);
        for decision in plan(&world, &self.models, &self.config.policy) {
            self.carry_out(decision, now);
        }
        self.report(now);
    }

    fn carry_out(&mut self, Decision { action, reason }: Decision, now: UnixMs) {
        match action {
            PlanAction::Dispatch { call: id, node } => {
                let options = &self.out.options;
                let target = self.nodes.iter().find(|target| *target.id() == node);
                if let (Some(call), Some(target)) = (self.calls.get_mut(&id), target) {
                    tracing::info!(call = %call.record.id, node = %node, reason, "call dispatched");
                    let loaded = target.view(now, options).loaded;
                    let loaded = loaded.as_ref() == Some(&call.record.model);
                    call.dispatch(node, target.base_url().to_owned(), loaded, now);
                }
            }
            PlanAction::Wake { node: id, call } => {
                let call = self.calls.get(&call).map(|call| call.record.id.as_str());
                tracing::info!(call, node = %id, reason, "waking a node");
                if let Some(node) = node_mut(&mut self.nodes, &id) {
                    node.wake_for_call(reason, now, &self.out);
                }
            }
            PlanAction::Preempt {
                call: id,
                node,
                place_for,
            } => {
                let other = self.calls.get(&place_for);
                let other = other.map(|call| call.record.id.clone());
                if let Some(call) = self.calls.get_mut(&id) {
                    tracing::info!(call = %call.record.id, node = %node, place_for = other, reason, "call preempted");
                    call.preempt(place_for);
                }
            }
            PlanAction::Expire { call } => {
                self.fail(call, Outcome::Expired, WaitFailure::Expired, now);
            }
            PlanAction::Unservable { call } => {
                let failure = WaitFailure::Unservable { reason };
                self.fail(call, Outcome::Unservable, failure, now);
            }
        }
    }

    /// Tells every waiting call where it stands.
    fn report(&mut self, now: UnixMs) {
        let views = self.views(now);
        // Models being loaded: a call for them runs where they are not ready.
        let loading: Vec<ModelId> = self
            .calls
            .values()
            .filter_map(|call| {
                let view = views.iter().find(|view| Some(&view.id) == call.node())?;
                let model = &call.record.model;
                (view.ready && view.loaded.as_ref() != Some(model)).then(|| model.clone())
            })
            .collect();
        for call in self.calls.values_mut().filter(|call| call.is_waiting()) {
            let state = wait_state(&call.record.model, &views, &loading);
            call.report(state);
        }
    }
}

fn wait_state(model: &ModelId, nodes: &[NodeView], loading: &[ModelId]) -> WaitState {
    let candidates = || {
        nodes
            .iter()
            .filter(|node| !node.maintenance && node.models.contains(model))
    };
    if loading.contains(model) {
        WaitState::Loading
    } else if candidates().any(|node| node.phase == NodePhase::Online && node.ready) {
        WaitState::Queued
    } else if candidates().any(|node| node.phase == NodePhase::Online) {
        WaitState::AgentConnected
    } else if candidates().any(|node| node.phase == NodePhase::Waking) {
        WaitState::Waking
    } else {
        WaitState::Queued
    }
}

fn node_mut<'a>(nodes: &'a mut [Node], id: &NodeId) -> Option<&'a mut Node> {
    nodes.iter_mut().find(|node| node.id() == id)
}

fn take_node(nodes: &mut Vec<Node>, id: &NodeId) -> Option<Node> {
    let position = nodes.iter().position(|node| node.id() == id)?;
    Some(nodes.swap_remove(position))
}

fn models(config: &GatewayConfig) -> BTreeMap<ModelId, ModelSpec> {
    config
        .models
        .iter()
        .map(|model| (model.id.clone(), model.clone()))
        .collect()
}

/// llama-swap's name for each model.
fn names(config: &GatewayConfig) -> BTreeMap<String, ModelId> {
    config
        .models
        .iter()
        .map(|model| (model.upstream_name().to_owned(), model.id.clone()))
        .collect()
}
