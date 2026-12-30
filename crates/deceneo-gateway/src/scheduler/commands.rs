//! The signed commands forwarded to the agents, and what becomes of them.
//!
//! The gateway cannot check a signature and does not need to: it records what
//! the envelope says, and the agent decides.

use std::collections::VecDeque;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_proto::{
    Action, Command, CommandStatus, CommandUpdate, NodeId, Service, SignedCommand, UnixMs,
};

use crate::store::{CommandRecord, Store};

/// Commands followed at the same time. One that finds no place pushes out the
/// oldest: its updates are no longer recorded.
const MAX_FOLLOWED: usize = 256;

const SHUTDOWN: &str = "shutdown";

/// Reads the command in the envelope; `None` if there is none that this build
/// understands.
pub(crate) fn open(envelope: &SignedCommand) -> Option<Command> {
    let payload = STANDARD.decode(&envelope.payload).ok()?;
    serde_json::from_slice(&payload).ok()
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Shutdown { .. } => SHUTDOWN,
        Action::RestartService {
            service: Service::LlamaSwap,
        } => "restart_service",
        Action::CollectDiagnostics => "collect_diagnostics",
    }
}

/// The commands delivered and not finished, oldest first.
#[derive(Default)]
pub(super) struct Commands {
    followed: VecDeque<CommandRecord>,
}

impl Commands {
    pub(super) fn delivered(
        &mut self,
        command: Command,
        node: &NodeId,
        now: UnixMs,
        store: &Store,
    ) {
        let record = CommandRecord {
            command_id: command.command_id,
            node: node.clone(),
            action: action_name(&command.action).to_owned(),
            issued_at: command.issued_at,
            delivered_at: Some(now),
            status: "delivered".to_owned(),
            updated_at: now,
            message: None,
        };
        store.record_command(record.clone());
        self.followed
            .retain(|followed| followed.command_id != record.command_id);
        if self.followed.len() == MAX_FOLLOWED {
            self.followed.pop_front();
        }
        self.followed.push_back(record);
    }

    /// Whether `command_id` is a shutdown of `node` that is being followed.
    pub(super) fn is_shutdown(&self, command_id: &str, node: &NodeId) -> bool {
        self.followed.iter().any(|record| {
            record.command_id == command_id && record.node == *node && record.action == SHUTDOWN
        })
    }

    /// The agent of `node` reports on a command. One that was not delivered
    /// to it by this run of the gateway is not followed.
    pub(super) fn updated(
        &mut self,
        update: CommandUpdate,
        node: &NodeId,
        now: UnixMs,
        store: &Store,
    ) {
        let position = self
            .followed
            .iter()
            .position(|record| record.command_id == update.command_id && record.node == *node);
        let Some(position) = position else {
            tracing::debug!(node = %node, "update of a command that is not followed");
            return;
        };
        let (status, last) = match update.status {
            CommandStatus::Accepted => ("accepted", false),
            CommandStatus::Running { .. } => ("running", false),
            CommandStatus::Succeeded => ("succeeded", true),
            CommandStatus::Failed => ("failed", true),
            CommandStatus::Rejected => ("rejected", true),
        };
        if let Some(record) = self.followed.get_mut(position) {
            record.status = status.to_owned();
            record.updated_at = now;
            record.message = update.message;
            store.record_command(record.clone());
        }
        if last {
            self.followed.remove(position);
        }
    }
}
