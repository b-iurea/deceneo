//! The options.

use std::path::PathBuf;
use std::time::Duration;

use clap::{Args, Parser, Subcommand};
use deceneo_proto::NodeId;

use crate::when::{Until, length};

/// Shows what the Deceneo gateway does, wakes nodes, signs commands for them
/// and makes keys.
#[derive(Debug, Parser)]
#[command(version)]
pub struct Arguments {
    #[command(flatten)]
    pub access: Access,
    /// Print JSON, for programs, instead of text for people.
    #[arg(long, global = true)]
    pub json: bool,
    #[command(subcommand)]
    pub task: Task,
}

/// How to reach the control API.
#[derive(Debug, Args)]
pub struct Access {
    /// The control API. On this machine only, because the token travels in
    /// clear: from another one go through an SSH tunnel.
    #[arg(
        long,
        global = true,
        env = "DECENEO_GATEWAY",
        default_value = "http://127.0.0.1:7080"
    )]
    pub gateway: String,
    /// The file that holds the token of the control API.
    #[arg(long, global = true, env = "DECENEO_TOKEN_FILE")]
    pub token_file: Option<PathBuf>,
}

#[derive(Debug, Subcommand)]
pub enum Task {
    /// Make a key that signs commands, and print the public half for the agents.
    Keygen {
        /// The name the agents will know it by, like `anna-2026`.
        #[arg(long, value_parser = key_id)]
        id: String,
        /// Where the private key goes. The file must not exist.
        #[arg(long)]
        out: PathBuf,
    },
    /// Make a key for a client, and print it once with its hash.
    HashKey,
    /// The nodes now.
    Nodes,
    /// The latest calls.
    Calls {
        /// How many, up to 1000.
        #[arg(long, default_value_t = 20)]
        limit: usize,
    },
    /// Wake a node.
    Wake {
        #[arg(long, value_parser = node_id)]
        node: NodeId,
        /// Goes into the log.
        #[arg(long, default_value = "asked by the operator")]
        reason: String,
    },
    /// Ask a node not to go off by itself before a time, or take that back.
    ///
    /// It takes the place of what was asked before, longer or shorter, and it
    /// still holds if the node starts again in the meantime.
    KeepAwake {
        #[arg(long, value_parser = node_id)]
        node: NodeId,
        /// A length like `2h` or `1h30m`, or a time like
        /// `2027-01-31T18:00:00+01:00`. At most 24 hours ahead.
        #[arg(long, required_unless_present = "cancel")]
        until: Option<Until>,
        /// Goes into the log.
        #[arg(long, default_value = "asked by the operator")]
        reason: String,
        /// Take back what was asked: the node goes off when it is idle.
        #[arg(long, conflicts_with_all = ["until", "reason"])]
        cancel: bool,
    },
    /// Sign a command for a node, send it and wait for its outcome.
    ///
    /// The exit code is 3 if the node rejects it, 4 if it fails, 5 if there is
    /// no outcome in time or the answer of the gateway is lost: then the node may
    /// still run it.
    Command(Order),
}

#[derive(Debug, Args)]
pub struct Order {
    #[command(subcommand)]
    pub action: Action,
    /// The node that has to run it. No other will.
    #[arg(long, global = true, value_parser = node_id)]
    pub node: Option<NodeId>,
    /// The private key made by `keygen`.
    #[arg(long, global = true, env = "DECENEO_SIGNING_KEY")]
    pub key: Option<PathBuf>,
    /// How long it may take in all, from sending it to its outcome, like
    /// `30s`. At most 10 minutes.
    #[arg(long, global = true, default_value = "15s", value_parser = wait)]
    pub wait: Duration,
}

#[derive(Debug, Subcommand)]
pub enum Action {
    /// Switch the node off.
    Shutdown {
        /// Even while it is serving requests.
        #[arg(long)]
        force: bool,
        /// Goes into the log of the node.
        #[arg(long, default_value = "asked by the operator")]
        reason: String,
    },
    /// Restart llama-swap.
    RestartService,
    /// Have the node look at itself and tell what it finds.
    Diagnostics,
}

/// Far longer than a node takes for any command.
const MAX_WAIT: Duration = Duration::from_secs(600);

fn wait(text: &str) -> Result<Duration, String> {
    let wait = length(text)?;
    if wait > MAX_WAIT {
        return Err("at most 10m".to_owned());
    }
    Ok(wait)
}

fn node_id(text: &str) -> Result<NodeId, String> {
    NodeId::new(text).map_err(|error| error.to_string())
}

/// What can stand on the left of `=` in the settings of the agents.
fn key_id(text: &str) -> Result<String, String> {
    let allowed = |ch: char| ch.is_ascii_alphanumeric() || ch == '-' || ch == '_';
    if (1..=64).contains(&text.len()) && text.chars().all(allowed) {
        Ok(text.to_owned())
    } else {
        Err("1 to 64 letters, digits, - and _".to_owned())
    }
}
