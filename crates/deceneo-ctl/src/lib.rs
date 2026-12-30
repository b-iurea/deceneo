//! `deceneo-ctl`, the operator's tool.
//!
//! It shows what the gateway is doing, wakes nodes and keeps them awake, and
//! makes keys. For what only the operator may order it signs a command here:
//! the private key never leaves this machine, and the gateway in the middle
//! cannot change a word of it.
//!
//! [`run`] is the program without its process: the arguments in, the text out.
//! What went wrong is a [`Failure`], which knows its exit code.

pub mod cli;
mod client;
mod command;
mod files;
mod keys;
mod show;
mod when;

use std::io::Write;

use anyhow::Context;
use deceneo_proto::{Clock, SystemClock};
use serde_json::{Value, json};

use cli::{Arguments, Task};
use client::Control;

/// Why the program ends with an exit code other than 0.
#[derive(Debug, thiserror::Error)]
pub enum Failure {
    /// It could not be asked, or the gateway said no.
    #[error("{0:#}")]
    Error(#[from] anyhow::Error),
    #[error("rejected: the node has not run the command: {0}")]
    Rejected(String),
    #[error("failed: the node has tried to run the command and could not: {0}")]
    Failed(String),
    #[error("no outcome yet: {0}")]
    NoOutcome(String),
    /// There is one, but whoever asked may not have seen it.
    #[error("the outcome could not be shown: {0}")]
    NotShown(String),
}

impl Failure {
    /// 2 is what `clap` uses for arguments that make no sense.
    pub fn exit_code(&self) -> u8 {
        match self {
            Self::Error(_) => 1,
            Self::Rejected(_) => 3,
            Self::Failed(_) => 4,
            Self::NoOutcome(_) | Self::NotShown(_) => 5,
        }
    }
}

/// Does what the arguments say and writes the result on `out`.
pub async fn run(arguments: Arguments, out: &mut dyn Write) -> Result<(), Failure> {
    let Arguments { access, json, task } = arguments;
    let control = || Control::new(&access);
    match task {
        Task::Keygen { id, out: path } => {
            let public = keys::keygen(&id, &path)?;
            if json {
                show::json(out, &json!({"key_id": id, "public_key": public}))?;
            } else {
                let text = format!(
                    "The private key is in {}. For the settings of the agents:\n\n\
                     [command_keys]\n{id} = \"{public}\"",
                    path.display()
                );
                show::line(out, &text)?;
            }
        }
        Task::HashKey => {
            let (key, hash) = keys::client_key()?;
            if json {
                show::json(out, &json!({"key": key, "key_sha256": hash}))?;
            } else {
                let text = format!(
                    "The key, for the client. It is not kept anywhere and cannot be shown \
                     again:\n\n{key}\n\nFor the configuration of the gateway:\n\n\
                     key_sha256 = \"{hash}\""
                );
                show::line(out, &text)?;
            }
        }
        Task::Nodes => {
            let answer = control()?.get("/control/v1/nodes").await?;
            if json {
                show::json(out, &answer)?;
            } else {
                show::nodes(out, &answer)?;
            }
        }
        Task::Calls { limit } => {
            let path = format!("/control/v1/calls?limit={limit}");
            let answer = control()?.get(&path).await?;
            if json {
                show::json(out, &answer)?;
            } else {
                show::calls(out, &answer)?;
            }
        }
        Task::Wake { node, reason } => {
            let path = format!("/control/v1/nodes/{node}/wake");
            let answer = control()?.post(&path, &json!({"reason": reason})).await?;
            done(out, json, &answer, &format!("{node} is being woken."))?;
        }
        Task::KeepAwake {
            node,
            until,
            reason,
            cancel: _,
        } => {
            let path = format!("/control/v1/nodes/{node}/keep-awake");
            // `clap` lets through one of `--until` and `--cancel`.
            let Some(until) = until else {
                let answer = control()?.delete(&path).await?;
                let text = format!("{node} goes off again by itself when it is idle.");
                return Ok(done(out, json, &answer, &text)?);
            };
            let until = until.after(SystemClock.now()).context("--until")?;
            let body = json!({"reason": reason, "until": until});
            let answer = control()?.post(&path, &body).await?;
            let until = when::text(until);
            let phase = answer.get("phase").and_then(Value::as_str);
            let text = match phase {
                None | Some("online") => {
                    format!("{node} will not go off by itself before {until}.")
                }
                Some(_) => format!(
                    "{node} is going off, and it may be too late to stop it. If it does go off, \
                     the request holds when it is on again, until {until}."
                ),
            };
            done(out, json, &answer, &text)?;
        }
        Task::Command(order) => {
            command::run(&control()?, order, json, out).await?;
        }
    }
    Ok(())
}

fn done(out: &mut dyn Write, json: bool, answer: &Value, text: &str) -> anyhow::Result<()> {
    if json {
        show::json(out, answer)
    } else {
        show::line(out, text)
    }
}
