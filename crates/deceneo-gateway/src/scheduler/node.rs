//! One node as the scheduler keeps it: the state machine of [`crate::nodes`]
//! with its effects carried out, the connection of its agent, its session.

use std::collections::BTreeMap;
use std::time::Duration;

use deceneo_proto::{
    GatewayMessage, Hello, InferenceState, ModelId, NodeId, NodeSpec, Policy, UnixMs,
};
use tokio::sync::oneshot;
use tokio::sync::oneshot::error::TryRecvError;

use super::call::elapsed;
use super::{ControlError, MAX_KEEP_AWAKE_MS, SchedulerDeps, SchedulerOptions};
use crate::agent_link::{ConnectionId, LinkError, LinkHandle};
use crate::nodes::{MAX_NEVER_READY, NodeEffect, NodeEvent, NodeRuntime, phase_name};
use crate::routing::{NodePhase, NodeView};
use crate::store::{NodeEventRecord, SessionId};

impl From<LinkError> for ControlError {
    fn from(error: LinkError) -> Self {
        match error {
            LinkError::Full => Self::Busy,
            LinkError::Closed => Self::NotConnected,
        }
    }
}

/// What a node acts on, and its settings.
pub(super) struct Outside {
    pub(super) deps: SchedulerDeps,
    pub(super) options: SchedulerOptions,
}

/// Whether an event has shown that the machine is down (or has been, for a
/// new boot): whatever was running on it is lost.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Machine {
    Down,
    AsBefore,
}

/// The operator asked for the node. It stands until the node has started
/// again or the time a wake may take has passed.
#[derive(Debug)]
struct OperatorWake {
    reason: String,
    at: UnixMs,
    /// The boot that was known at the time. `None`: not known yet, the next
    /// one to connect may be the one that is shutting down.
    boot_id: Option<String>,
}

/// What the agent is told about staying on each time it connects, whatever has
/// become of it in the meantime.
#[derive(Debug)]
enum KeepAwake {
    /// The operator has asked for it.
    Asked { reason: String, until: UnixMs },
    /// He has taken it back, or its time has come: by its own clock the agent
    /// may go on for longer.
    Over {
        /// Hears when the agent has read it, on the connection it has now.
        /// `None`: it has still to be sent on that one.
        read: Option<oneshot::Receiver<()>>,
    },
}

fn stay_on(reason: &str, until: UnixMs) -> GatewayMessage {
    let reason = reason.to_owned();
    GatewayMessage::KeepAwake { reason, until }
}

/// Nothing is asked for any more: a time that has passed for any clock, whatever
/// that of the node says.
fn stay_on_no_more() -> GatewayMessage {
    stay_on("over", UnixMs(0))
}

pub(super) struct Node {
    runtime: NodeRuntime,
    wake_timeout_s: u64,
    unreachable_grace_s: u64,
    /// The last connection announced: messages of any other are ignored.
    connection: Option<ConnectionId>,
    /// The same connection, while it is open.
    link: Option<LinkHandle>,
    /// When it closed.
    disconnected_at: Option<UnixMs>,
    /// The connection was closed on purpose at this time.
    closed_link_at: Option<UnixMs>,
    /// A call sent to it ended at this time without an answer: the connection
    /// failed, or the engine stopped.
    failed_at: Option<UnixMs>,
    /// The node is `Waking`, `Unreachable`, or `Online` without being ready,
    /// since then.
    coming: Option<(NodePhase, UnixMs)>,
    operator_wake: Option<OperatorWake>,
    /// Why the node was woken, for the session that starts.
    wake_reason: Option<String>,
    /// Why the agent says the node is shutting down, for the session that ends.
    shutdown_reason: Option<String>,
    /// What the operator has asked for, until it is over and the agent is known
    /// to have read that it is.
    keep_awake: Option<KeepAwake>,
    session: Option<SessionId>,
    /// The session is of the previous run of the gateway, adopted at this
    /// time: nobody has confirmed it yet.
    adopted_at: Option<UnixMs>,
}

impl Node {
    pub(super) fn new(spec: NodeSpec, policy: &Policy, names: BTreeMap<String, ModelId>) -> Self {
        Self {
            runtime: NodeRuntime::new(spec, policy, names),
            wake_timeout_s: policy.wake_timeout_s,
            unreachable_grace_s: policy.unreachable_grace_s,
            connection: None,
            link: None,
            disconnected_at: None,
            closed_link_at: None,
            failed_at: None,
            coming: None,
            operator_wake: None,
            wake_reason: None,
            shutdown_reason: None,
            keep_awake: None,
            session: None,
            adopted_at: None,
        }
    }

    pub(super) fn id(&self) -> &NodeId {
        &self.runtime.spec().id
    }

    pub(super) fn base_url(&self) -> &str {
        &self.runtime.spec().llama_swap_url
    }

    pub(super) fn is_online(&self) -> bool {
        self.runtime.phase() == NodePhase::Online
    }

    /// The connection is the one to listen to.
    pub(super) fn listens_to(&self, connection: ConnectionId) -> bool {
        self.connection == Some(connection)
    }

    /// The node as the planner must see it.
    pub(super) fn view(&self, now: UnixMs, options: &SchedulerOptions) -> NodeView {
        let within =
            |since: Option<UnixMs>, limit| since.is_some_and(|since| elapsed(since, now) < limit);
        let mut view = self.runtime.view();
        let coming_since = self.coming.map(|(_, since)| since);
        view.coming_for = coming_since.map_or(Duration::ZERO, |since| elapsed(since, now));
        let grace = options.reconnect_grace;
        let about_to_be_back = within(self.closed_link_at, grace) || within(self.adopted_at, grace);
        if !self.is_online() && about_to_be_back {
            view.phase = NodePhase::Waking;
            view.cause = None;
            view.held_off_until = None;
        }
        if within(self.failed_at, options.failure_pause) {
            view.ready = false;
        }
        view
    }

    pub(super) fn reconfigure(
        &mut self,
        spec: NodeSpec,
        policy: &Policy,
        names: BTreeMap<String, ModelId>,
    ) {
        self.wake_timeout_s = policy.wake_timeout_s;
        self.unreachable_grace_s = policy.unreachable_grace_s;
        if self.runtime.reconfigure(spec, policy, names).is_err() {
            // The caller looks nodes up by id.
            tracing::error!(node = %self.id(), "a node was given the settings of another");
        }
    }

    /// Goes on with a session left open by the previous run.
    pub(super) fn adopt_session(&mut self, session: SessionId, now: UnixMs) {
        self.session = Some(session);
        self.adopted_at = Some(now);
    }

    pub(super) fn has_session(&self) -> bool {
        self.session.is_some()
    }

    pub(super) fn connected(
        &mut self,
        connection: ConnectionId,
        hello: Hello,
        link: LinkHandle,
        now: UnixMs,
        out: &Outside,
    ) -> Machine {
        let boot_id = hello.boot_id.clone();
        let rebooted = self.runtime.boot_id().is_some_and(|known| known != boot_id);
        if rebooted {
            // Nothing is left of what had failed.
            self.failed_at = None;
            let down_at = self.disconnected_at.unwrap_or(now);
            self.close_session(down_at, "rebooted", out);
        }
        match &mut self.operator_wake {
            Some(wake) if wake.boot_id.as_ref().is_some_and(|old| *old != boot_id) => {
                self.operator_wake = None;
            }
            Some(wake) => wake.boot_id = Some(boot_id),
            None => {}
        }
        // What the last connection is not known to have carried is lost.
        if let Some(KeepAwake::Over { read }) = &mut self.keep_awake
            && read.take().is_some_and(|mut read| read.try_recv().is_ok())
        {
            self.keep_awake = None;
        }
        self.connection = Some(connection);
        self.link = Some(link);
        self.disconnected_at = None;
        self.adopted_at = None;
        if let Some(KeepAwake::Asked { reason, until }) = &self.keep_awake
            && *until > now
        {
            // If it cannot be sent the connection is over already, and there
            // will be another.
            let _ = self.send(stay_on(reason, *until));
        }
        self.end_keep_awake(now);
        let machine = self.apply(NodeEvent::AgentConnected(hello), now, out);
        if rebooted { Machine::Down } else { machine }
    }

    pub(super) fn disconnected(&mut self, now: UnixMs, out: &Outside) -> Machine {
        self.link = None;
        self.disconnected_at = Some(now);
        self.apply(NodeEvent::AgentDisconnected, now, out)
    }

    pub(super) fn inference(&mut self, state: InferenceState, now: UnixMs, out: &Outside) {
        self.apply(NodeEvent::Inference(state), now, out);
    }

    pub(super) fn shutting_down(&mut self, reason: String, now: UnixMs, out: &Outside) {
        self.shutdown_reason = Some(reason.clone());
        self.apply(NodeEvent::ShuttingDown { reason }, now, out);
    }

    pub(super) fn shutdown_cancelled(&mut self, now: UnixMs, out: &Outside) {
        self.shutdown_reason = None;
        self.apply(NodeEvent::ShutdownCancelled, now, out);
    }

    /// The operator asks for the node not to go off by itself before `until`, in
    /// place of what was asked before. Answers with the phase of the node: one
    /// that is going off may go all the same, and then the request holds when
    /// it is on again.
    pub(super) fn keep_awake(
        &mut self,
        reason: String,
        until: UnixMs,
    ) -> Result<NodePhase, ControlError> {
        self.send(stay_on(&reason, until))?;
        self.keep_awake = Some(KeepAwake::Asked { reason, until });
        Ok(self.runtime.phase())
    }

    /// The operator takes it back. The agent is told even if nothing is known of
    /// a request here: it may have one from before the gateway started.
    pub(super) fn cancel_keep_awake(&mut self) -> Result<NodePhase, ControlError> {
        let read = match self.send_confirmed(stay_on_no_more()) {
            Ok(read) => Some(read),
            // The agent hears of it as soon as it can.
            Err(_) if self.keep_awake.is_some() => None,
            Err(error) => return Err(error),
        };
        self.keep_awake = Some(KeepAwake::Over { read });
        Ok(self.runtime.phase())
    }

    /// Tells the agent that a request is over, and lets go of it once the agent
    /// has read that. A connection may be dead and take what is written to it all
    /// the same.
    fn end_keep_awake(&mut self, now: UnixMs) {
        if let Some(KeepAwake::Asked { until, .. }) = &self.keep_awake
            && *until <= now
        {
            self.keep_awake = Some(KeepAwake::Over { read: None });
        }
        let Some(KeepAwake::Over { read }) = &mut self.keep_awake else {
            return;
        };
        self.keep_awake = match read.as_mut().map(oneshot::Receiver::try_recv) {
            Some(Ok(())) => None,
            // On its way, or lost with a connection that nobody knows is dead.
            Some(Err(TryRecvError::Empty)) => return,
            Some(Err(TryRecvError::Closed)) | None => {
                let read = self.send_confirmed(stay_on_no_more()).ok();
                Some(KeepAwake::Over { read })
            }
        };
    }

    /// A call sent to it has just ended without an answer, or before the end of
    /// it. Until the pause is over nothing the agent says ends it, short of a
    /// new boot: the end of that very call makes the agent report, and what it
    /// reports may be a model whose engine is dead.
    pub(super) fn failed(&mut self, now: UnixMs) {
        self.failed_at = Some(now);
    }

    /// A call needs the node.
    pub(super) fn wake_for_call(&mut self, reason: &'static str, now: UnixMs, out: &Outside) {
        self.wake(reason.to_owned(), now, out);
    }

    pub(super) fn wake_for_operator(&mut self, reason: &str, now: UnixMs, out: &Outside) {
        if self.is_online() {
            // It is not woken, but the times it was woken for nothing are over.
            self.apply(NodeEvent::OperatorWake, now, out);
            return;
        }
        let reason = format!("operator: {reason}");
        self.operator_wake = Some(OperatorWake {
            reason: reason.clone(),
            at: now,
            boot_id: self.runtime.boot_id().map(str::to_owned),
        });
        self.wake_reason = Some(reason);
        self.apply(NodeEvent::OperatorWake, now, out);
    }

    /// The operator has sent a shutdown: a wake asked for before it is over.
    pub(super) fn shutdown_ordered(&mut self, now: UnixMs, out: &Outside) {
        self.operator_wake = None;
        self.apply(NodeEvent::ShutdownOrdered(true), now, out);
    }

    /// What the agent makes of the order.
    pub(super) fn shutdown_goes_on(&mut self, goes_on: bool, now: UnixMs, out: &Outside) {
        self.apply(NodeEvent::ShutdownOrdered(goes_on), now, out);
    }

    fn wake(&mut self, reason: String, now: UnixMs, out: &Outside) {
        self.wake_reason = Some(reason.clone());
        self.apply(NodeEvent::WakeRequested { reason }, now, out);
    }

    /// Asks again for a node the operator wants up and that has gone down
    /// all the same.
    pub(super) fn settle(&mut self, now: UnixMs, out: &Outside) {
        let Some(wake) = &mut self.operator_wake else {
            return;
        };
        wake.at = wake.at.min(now);
        if elapsed(wake.at, now).as_secs() >= self.wake_timeout_s {
            self.operator_wake = None;
        } else if self.runtime.is_down() {
            let reason = wake.reason.clone();
            self.wake(reason, now, out);
        }
    }

    pub(super) fn tick(&mut self, now: UnixMs, out: &Outside) -> Machine {
        // If the clock was set back, what lasts from an instant lasts from now.
        for since in [
            &mut self.closed_link_at,
            &mut self.failed_at,
            &mut self.adopted_at,
        ] {
            *since = since.map(|since| since.min(now));
        }
        self.coming = self.coming.map(|(phase, since)| (phase, since.min(now)));
        if let Some(KeepAwake::Asked { until, .. }) = &mut self.keep_awake {
            *until = (*until).min(UnixMs(now.0 + MAX_KEEP_AWAKE_MS));
        }
        self.end_keep_awake(now);
        if let Some(adopted_at) = self.adopted_at
            && elapsed(adopted_at, now).as_secs() >= self.unreachable_grace_s
        {
            self.adopted_at = None;
            self.close_session(now, "gateway_restarted", out);
        }
        self.apply(NodeEvent::Tick, now, out)
    }

    /// The node is no longer in the configuration, and nobody will follow it.
    pub(super) fn retire(mut self, now: UnixMs, out: &Outside) {
        if let Some(link) = self.link.take() {
            link.send_away();
        }
        self.close_session(now, "node_removed", out);
    }

    /// Writes to the agent, without waiting for it.
    pub(super) fn send(&self, message: GatewayMessage) -> Result<(), ControlError> {
        Ok(self.link()?.try_send(message)?)
    }

    /// The same; the receiver hears when the agent has read the message, or that
    /// it never will.
    fn send_confirmed(
        &self,
        message: GatewayMessage,
    ) -> Result<oneshot::Receiver<()>, ControlError> {
        Ok(self.link()?.try_send_confirmed(message)?)
    }

    fn link(&self) -> Result<&LinkHandle, ControlError> {
        self.link.as_ref().ok_or(ControlError::NotConnected)
    }

    /// Feeds the state machine and does what it asks for.
    fn apply(&mut self, event: NodeEvent, now: UnixMs, out: &Outside) -> Machine {
        let mut machine = Machine::AsBefore;
        for effect in self.runtime.apply(event, now) {
            match effect {
                NodeEffect::SendWol => {
                    if let Err(error) = out.deps.wake.send(self.runtime.spec().mac) {
                        tracing::warn!(node = %self.id(), %error, "cannot send a Wake-on-LAN packet");
                    }
                }
                NodeEffect::CloseLink => {
                    if let Some(link) = &self.link {
                        link.close();
                    }
                    self.closed_link_at = Some(now);
                }
                NodeEffect::NeverReady { times } => self.warn_never_ready(times),
                NodeEffect::Record { from, to, cause } => {
                    let held_off = self.runtime.held_off_until();
                    tracing::info!(
                        node = %self.id(),
                        from = phase_name(from),
                        to = phase_name(to),
                        cause,
                        calls_held_off_s = held_off.map(|until| elapsed(now, until).as_secs()),
                        "node phase changed"
                    );
                    out.deps
                        .store
                        .record_node_event(NodeEventRecord::phase_change(
                            self.id().clone(),
                            now,
                            from,
                            to,
                            &cause,
                        ));
                    if self.entered(to, &cause, now, out) == Machine::Down {
                        machine = Machine::Down;
                    }
                }
            }
        }
        let phase = self.runtime.phase();
        let is_coming = match phase {
            NodePhase::Waking | NodePhase::Unreachable => true,
            NodePhase::Online => !self.runtime.is_ready(),
            _ => false,
        };
        let since = self.coming.filter(|(before, _)| *before == phase);
        self.coming = is_coming.then(|| since.unwrap_or((phase, now)));
        // Not only on a change of phase: a node that has restarted in no time
        // may never have been seen to leave `Online`.
        if self.is_online() {
            let reason = self.wake_reason.take();
            if self.session.is_none() {
                let reason = reason.as_deref().unwrap_or("not_requested");
                self.session = Some(out.deps.store.open_session(self.id(), now, reason));
            }
        }
        machine
    }

    fn warn_never_ready(&self, times: u32) {
        let node = self.id();
        if times == MAX_NEVER_READY {
            tracing::error!(
                %node,
                times,
                "the node has been on several times in a row without ever being ready: calls no \
                 longer wake it. Its agent says what is wrong with llama-swap in its log. When \
                 it is put right: deceneo-ctl wake --node {node}"
            );
        } else {
            tracing::warn!(%node, times, "the node has been on without ever being ready");
        }
    }

    /// What a new phase says about the machine and its session.
    fn entered(&mut self, phase: NodePhase, cause: &str, now: UnixMs, out: &Outside) -> Machine {
        match phase {
            NodePhase::Online => {
                self.closed_link_at = None;
                Machine::AsBefore
            }
            NodePhase::Off => {
                self.close_session(now, cause, out);
                Machine::Down
            }
            // It was shutting down, was asked to wake and has not: with no
            // agent connected there is no machine behind it.
            NodePhase::Error { .. } if self.link.is_none() => {
                self.close_session(self.disconnected_at.unwrap_or(now), cause, out);
                Machine::Down
            }
            _ => Machine::AsBefore,
        }
    }

    /// The reason the agent gave for the shutdown, if any, says more than
    /// `cause`.
    fn close_session(&mut self, at: UnixMs, cause: &str, out: &Outside) {
        let reason = self.shutdown_reason.take();
        if let Some(session) = self.session.take() {
            let reason = reason.as_deref().unwrap_or(cause);
            out.deps.store.close_session(session, at, reason, None);
        }
    }
}
