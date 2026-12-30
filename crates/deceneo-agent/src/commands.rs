//! Signed commands: which ones are accepted, and the record that keeps each
//! one from running twice.
//!
//! The executor decides and writes; it does not run the shutdown, which takes
//! time and is the same sequence an idle node goes through. [`Executor::handle`]
//! says whether a command may run, whoever runs it does so, and
//! [`Executor::finish`] writes down how it went. Everything here blocks (it
//! waits for the disk and asks systemd about the clock): call it from a
//! blocking task.
//!
//! # Rules
//!
//! - **The signature comes first.** Nothing of a command that is not signed by
//!   a trusted key is used, except its id, to say that it was refused.
//! - **Time must be trustworthy.** Until the clock is synchronised nobody can
//!   tell whether a command has expired, so it is refused. The clock is read
//!   after asking: the correction may come in that moment.
//! - **An id is used once**, whatever became of it: a command that was refused
//!   because requests were running does not run later, when somebody sends it
//!   again. The operator signs a new one. Only a command that was refused
//!   because of its signature, its address or its time leaves no trace: it
//!   will be refused again for the same reason, and the journal cannot be
//!   filled by who does not hold a key.
//! - **The journal fails closed**: it is written, and on the disk, before the
//!   command runs; if it cannot be read or written, commands are refused.

mod journal;

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::Arc;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_proto::{
    Action, Clock, Command, CommandStatus, CommandUpdate, NodeId, Service, SignedCommand, verify,
};
use ed25519_dalek::VerifyingKey;
use serde::Deserialize;

use crate::power::Power;
use crate::shutdown::NOT_WAKEABLE;
use journal::{Entry, Journal, Outcome};

/// What the node is doing when a command arrives.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Situation {
    /// `None`: llama-swap does not answer, nobody can tell.
    pub in_flight: Option<u32>,
    pub wake_on_lan: Option<bool>,
    /// The node is already being powered off.
    pub shutting_down: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Decision {
    /// To be reported as it is.
    Refused(CommandUpdate),
    /// Written in the journal: run it, then call [`Executor::finish`].
    Accepted { command_id: String, action: Action },
}

pub struct Executor {
    keys: BTreeMap<String, VerifyingKey>,
    node_id: NodeId,
    journal: Journal,
    power: Arc<dyn Power>,
    clock: Arc<dyn Clock>,
}

impl Executor {
    /// `clock` is the wall clock, which the commands are dated with.
    pub fn new(
        keys: BTreeMap<String, VerifyingKey>,
        node_id: NodeId,
        journal: PathBuf,
        power: Arc<dyn Power>,
        clock: Arc<dyn Clock>,
    ) -> Self {
        Self {
            keys,
            node_id,
            journal: Journal::new(journal),
            power,
            clock,
        }
    }

    /// Whether the command may run now. An accepted one is in the journal by
    /// the time this returns.
    pub fn handle(&mut self, envelope: &SignedCommand, situation: &Situation) -> Decision {
        match self.accept(envelope, situation) {
            Ok(command) => Decision::Accepted {
                command_id: command.command_id,
                action: command.action,
            },
            Err(why) => {
                let update = refused(envelope, &why);
                tracing::warn!(command = %update.command_id, why, "command refused");
                Decision::Refused(update)
            }
        }
    }

    fn accept(
        &mut self,
        envelope: &SignedCommand,
        situation: &Situation,
    ) -> Result<Command, String> {
        if !self.power.clock_synced() {
            return Err("the clock of the node is not synchronised yet".to_owned());
        }
        let now = self.clock.now();
        let command =
            verify(envelope, &self.keys, &self.node_id, now).map_err(|error| error.to_string())?;
        if !is_id(&command.command_id) {
            return Err("the id of the command is not usable".to_owned());
        }
        match self.journal.find(&command.command_id) {
            Ok(None) => {}
            Ok(Some(_)) => return Err("this command has already been received".to_owned()),
            Err(error) => return Err(unusable(&error)),
        }
        if let Err(error) = self.journal.trim(now) {
            // The journal is whole, only longer than it should be.
            tracing::warn!(%error, "cannot shorten the command journal");
        }
        let objection = objection(&command.action, situation);
        let outcome = match objection {
            Some(_) => Outcome::Rejected,
            None => Outcome::Started,
        };
        let written = self.journal.append(Entry {
            id: command.command_id.clone(),
            action: action_name(&command.action).to_owned(),
            outcome,
            at: now,
            expires_at: command.expires_at,
        });
        match (objection, written) {
            (Some(why), _) => Err(why),
            (None, Err(error)) => Err(unusable(&error)),
            (None, Ok(())) => Ok(command),
        }
    }

    /// Writes down how a command that was accepted went, and says it. `Ok`
    /// may carry a text for the operator, `Err` says what went wrong.
    pub fn finish(
        &mut self,
        command_id: &str,
        result: Result<Option<String>, String>,
    ) -> CommandUpdate {
        let (status, outcome, message) = match result {
            Ok(message) => (CommandStatus::Succeeded, Outcome::Succeeded, message),
            Err(why) => (CommandStatus::Failed, Outcome::Failed, Some(why)),
        };
        if let Err(error) = self.write_outcome(command_id, outcome) {
            // It has run, and its id is in the journal: only the outcome is
            // missing there.
            tracing::error!(command = command_id, %error, "cannot write the outcome of a command");
        }
        tracing::info!(command = command_id, ?outcome, "command over");
        update(command_id, status, message)
    }

    fn write_outcome(&mut self, command_id: &str, outcome: Outcome) -> std::io::Result<()> {
        let Some(started) = self.journal.find(command_id)?.cloned() else {
            return Err(std::io::Error::other("the command is not in the journal"));
        };
        self.journal.append(Entry {
            outcome,
            at: self.clock.now(),
            ..started
        })
    }
}

/// Why an authentic command cannot run now.
fn objection(action: &Action, situation: &Situation) -> Option<String> {
    match action {
        Action::CollectDiagnostics => None,
        Action::Shutdown { .. } | Action::RestartService { .. } if situation.shutting_down => {
            Some("the node is already being powered off".to_owned())
        }
        Action::RestartService { .. } => None,
        // Not even with `force`.
        Action::Shutdown { .. } if situation.wake_on_lan == Some(false) => {
            Some(NOT_WAKEABLE.to_owned())
        }
        Action::Shutdown { force: true, .. } => None,
        Action::Shutdown { force: false, .. } => match situation.in_flight {
            Some(0) => None,
            Some(count) => Some(format!("{count} requests in flight")),
            None => {
                Some("llama-swap does not answer: the requests in flight are unknown".to_owned())
            }
        },
    }
}

fn unusable(error: &std::io::Error) -> String {
    tracing::error!(%error, "the command journal cannot be used");
    "the journal of the commands cannot be used".to_owned()
}

fn action_name(action: &Action) -> &'static str {
    match action {
        Action::Shutdown { .. } => "shutdown",
        Action::RestartService {
            service: Service::LlamaSwap,
        } => "restart_service",
        Action::CollectDiagnostics => "collect_diagnostics",
    }
}

/// Something that can be written in a log and sent back.
fn is_id(id: &str) -> bool {
    (1..=128).contains(&id.len()) && !id.chars().any(char::is_control)
}

fn update(command_id: &str, status: CommandStatus, message: Option<String>) -> CommandUpdate {
    CommandUpdate {
        command_id: command_id.to_owned(),
        status,
        message,
    }
}

/// The refusal of a command. Its id is read without trusting it, only so that
/// the gateway knows which one is meant.
pub fn refused(envelope: &SignedCommand, why: &str) -> CommandUpdate {
    #[derive(Deserialize)]
    struct Claim {
        command_id: String,
    }
    let id = STANDARD
        .decode(&envelope.payload)
        .ok()
        .and_then(|payload| serde_json::from_slice::<Claim>(&payload).ok())
        .map(|claim| claim.command_id)
        .filter(|id| is_id(id));
    let id = id.as_deref().unwrap_or("unknown");
    update(id, CommandStatus::Rejected, Some(why.to_owned()))
}
