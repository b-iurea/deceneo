//! Signed commands: signed here, sent, and followed until their outcome.

use std::io::Write;
use std::time::Duration;

use anyhow::Context;
use deceneo_proto::{Action, Clock, Command, NodeId, Service, SystemClock, UnixMs};
use serde_json::{Value, json};
use tokio::time::{Instant, sleep};

use crate::cli::{self, Order};
use crate::client::{Control, Unanswered};
use crate::keys::{Signer, command_id};
use crate::{Failure, show, when};

/// How long the node may take to begin. Short, so that a command nobody waits
/// for any more does not run by surprise; and as long as the difference
/// between two clocks that the agents put up with.
const VALID_MS: i64 = 60_000;
/// Between two looks at the outcome.
const PAUSE: Duration = Duration::from_millis(200);

pub async fn run(
    control: &Control,
    order: Order,
    json: bool,
    out: &mut dyn Write,
) -> Result<(), Failure> {
    let node = order.node.context("for which node? Say it with --node")?;
    let key = order
        .key
        .context("which key signs it? Say it with --key or DECENEO_SIGNING_KEY")?;
    let signer = Signer::load(&key)?;
    let now = SystemClock.now();
    let command = Command {
        command_id: command_id()?,
        node_id: node.clone(),
        issued_at: now,
        expires_at: UnixMs(now.0.saturating_add(VALID_MS)),
        action: action(order.action),
    };
    let id = &command.command_id;
    let unknown = json!({"command_id": id, "node": node, "status": "unknown"});
    let body = json!({"node": node, "command": signer.sign(&command)});
    let deadline = Instant::now() + order.wait;
    let sent = control.send("/control/v1/commands", &body, order.wait);
    match sent.await {
        Ok(_) => {}
        Err(Unanswered::Refused(error)) => return Err(error.into()),
        Err(Unanswered::Lost(error)) => {
            if json {
                // If it cannot be printed, the error says all of it.
                let _ = show::json(out, &unknown);
            }
            return Err(Failure::NoOutcome(format!(
                "what has become of command {id} is not known, because the answer to it was \
                 lost ({}). {}",
                show::clean(&format!("{error:#}")),
                may_still_run(&node, command.expires_at),
            )));
        }
    }
    // It has left. Whoever cannot be told must not take it for a command that
    // was never sent, and send another.
    let untold = |error: anyhow::Error, last: &Value| {
        if is_over(last) {
            return Failure::NotShown(format!(
                "command {id}, sent to {node}, has ended as \"{}\" ({error:#}).",
                status(last),
            ));
        }
        Failure::NoOutcome(format!(
            "command {id} was sent to {node}, which may begin it until {}, but what has become \
             of it could not be shown ({error:#}). The last known state is \"{}\".",
            when::text(command.expires_at),
            show::clean(status(last)),
        ))
    };
    if !json {
        show::line(out, &format!("Sent to {node} as {id}."))
            .map_err(|error| untold(error, &unknown))?;
    }

    let answer = follow(control, id, deadline).await.unwrap_or(unknown);
    if json {
        show::json(out, &answer).map_err(|error| untold(error, &answer))?;
    }
    let done = outcome(&answer, &node, command.expires_at)?;
    if !json {
        show::line(out, &done).map_err(|error| untold(error, &answer))?;
    }
    Ok(())
}

fn action(action: cli::Action) -> Action {
    match action {
        cli::Action::Shutdown { force, reason } => Action::Shutdown { reason, force },
        cli::Action::RestartService => Action::RestartService {
            service: Service::LlamaSwap,
        },
        cli::Action::Diagnostics => Action::CollectDiagnostics,
    }
}

fn may_still_run(node: &NodeId, expires_at: UnixMs) -> String {
    let until = when::text(expires_at);
    format!("Until {until} {node} may still begin it.")
}

/// The last the gateway knows about the command: its outcome, if there is one
/// before `deadline`. A question that fails is asked again, and none is waited
/// for longer than that.
async fn follow(control: &Control, id: &str, deadline: Instant) -> Option<Value> {
    let mut seen = None;
    loop {
        let left = deadline.saturating_duration_since(Instant::now());
        if let Ok(answer) = control.get_within("/control/v1/commands", left).await
            && let Some(command) = find(&answer, id)
        {
            seen = Some(command.clone());
            if is_over(command) {
                return seen;
            }
        }
        if Instant::now() + PAUSE > deadline {
            return seen;
        }
        sleep(PAUSE).await;
    }
}

fn find<'a>(answer: &'a Value, id: &str) -> Option<&'a Value> {
    let commands = answer.get("commands")?.as_array()?;
    commands
        .iter()
        .find(|command| command.get("command_id").and_then(Value::as_str) == Some(id))
}

fn status(command: &Value) -> &str {
    let status = command.get("status").and_then(Value::as_str);
    status.unwrap_or("unknown")
}

/// Whether the command has come to its end, well or not.
fn is_over(command: &Value) -> bool {
    matches!(status(command), "succeeded" | "failed" | "rejected")
}

/// What to say of a command that has succeeded.
fn outcome(command: &Value, node: &NodeId, expires_at: UnixMs) -> Result<String, Failure> {
    let message = command.get("message").and_then(Value::as_str);
    let why = show::clean(message.unwrap_or("it does not say why"));
    match status(command) {
        "succeeded" => {
            let said = message.map(|text| format!(" {}", show::clean(text)));
            Ok(format!("Done.{}", said.unwrap_or_default()))
        }
        "rejected" => Err(Failure::Rejected(why)),
        "failed" => Err(Failure::Failed(why)),
        last => Err(Failure::NoOutcome(format!(
            "the last known state is \"{}\". {}",
            show::clean(last),
            may_still_run(node, expires_at),
        ))),
    }
}
