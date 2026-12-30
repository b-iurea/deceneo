//! Everything the page shows, in one JSON:
//!
//! ```json
//! {
//!   "now": 1800000000400,
//!   "at": 1800000000000,
//!   "answering": true,
//!   "nodes": [], "waiting": [], "running": [], "waiting_calls": 0, "running_calls": 0,
//!   "calls": [], "sessions": [], "commands": [], "telemetry": [],
//!   "health": {},
//!   "errors": {"calls": "database_unavailable"}
//! }
//! ```
//!
//! - `at` is when the gateway was asked and `now` when this answer left, both
//!   by the clock of this machine: ages are computed from them, not from the
//!   clock of the browser.
//! - What could not be had is `null`, and `errors` says why in a word: that of
//!   the control API, or one of `unreachable`, `timeout`, `broken_answer`. The
//!   calls that wait and run come with the nodes, and fail with them.
//! - `answering` is false when the gateway has not answered anything at all.
//!
//! The entries are those of the control API, as they are.
//!
//! An answer is used again for [`FRESH`], and whoever asks while the gateway is
//! being asked waits for that answer: many tabs cost as much as one.

use std::time::Duration;

use deceneo_proto::{Clock, SystemClock};
use serde_json::{Map, Value, json};
use tokio::sync::Mutex;
use tokio::time::Instant;

use crate::gateway::{Gateway, Question, Trouble};

/// How long an answer is good for whoever comes next.
const FRESH: Duration = Duration::from_secs(1);

/// The lists that come with the nodes, and how long they are in full.
const WITH_NODES: [&str; 4] = ["waiting", "running", "waiting_calls", "running_calls"];

pub(crate) struct Overview {
    gateway: Gateway,
    /// Held while the gateway is asked.
    last: Mutex<Option<Last>>,
}

struct Last {
    taken: Instant,
    /// Without `now`.
    parts: Map<String, Value>,
}

impl Overview {
    pub(crate) fn new(gateway: Gateway) -> Self {
        Self {
            gateway,
            last: Mutex::new(None),
        }
    }

    pub(crate) async fn get(&self) -> Value {
        let mut last = self.last.lock().await;
        let parts = match last.as_ref() {
            Some(last) if last.taken.elapsed() < FRESH => last.parts.clone(),
            _ => {
                let parts = self.gather().await;
                let before = last.as_ref().and_then(|last| last.parts.get("errors"));
                log_changes(before, parts.get("errors"));
                *last = Some(Last {
                    taken: Instant::now(),
                    parts: parts.clone(),
                });
                parts
            }
        };
        drop(last);
        let mut answer = parts;
        answer.insert("now".to_owned(), json!(SystemClock.now()));
        Value::Object(answer)
    }

    async fn gather(&self) -> Map<String, Value> {
        let at = SystemClock.now();
        let ask = |question| self.gateway.ask(question);
        let (nodes, calls, sessions, commands, telemetry, health) = tokio::join!(
            ask(Question::Nodes),
            ask(Question::Calls),
            ask(Question::Sessions),
            ask(Question::Commands),
            ask(Question::Telemetry),
            ask(Question::Health),
        );
        let mut parts = Parts::default();
        let mut nodes = parts.look(nodes);
        for name in WITH_NODES {
            let value = nodes.as_mut().ok().and_then(|nodes| nodes.get_mut(name));
            let value = value.map(Value::take).unwrap_or_default();
            parts.found.insert(name.to_owned(), value);
        }
        parts.list("nodes", nodes);
        for (name, answer) in [
            ("calls", calls),
            ("sessions", sessions),
            ("commands", commands),
            ("telemetry", telemetry),
        ] {
            let answer = parts.look(answer);
            parts.list(name, answer);
        }
        let health = parts.look(health);
        parts.put("health", health);
        let Parts {
            mut found,
            errors,
            answering,
        } = parts;
        found.insert("at".to_owned(), json!(at));
        found.insert("answering".to_owned(), json!(answering));
        found.insert("errors".to_owned(), Value::Object(errors));
        found
    }
}

#[derive(Default)]
struct Parts {
    found: Map<String, Value>,
    errors: Map<String, Value>,
    answering: bool,
}

impl Parts {
    /// Takes note of whether there was an answer.
    fn look(&mut self, answer: Result<Value, Trouble>) -> Result<Value, Trouble> {
        self.answering |= !matches!(&answer, Err(trouble) if trouble.is_silence());
        answer
    }

    /// An answer is an object with the list under its name.
    fn list(&mut self, name: &str, answer: Result<Value, Trouble>) {
        let list = answer.and_then(|mut answer| match answer.get_mut(name) {
            Some(list) if list.is_array() => Ok(list.take()),
            _ => Err(Trouble::BrokenAnswer),
        });
        self.put(name, list);
    }

    fn put(&mut self, name: &str, value: Result<Value, Trouble>) {
        let value = value.unwrap_or_else(|trouble| {
            self.errors.insert(name.to_owned(), trouble.word().into());
            Value::Null
        });
        self.found.insert(name.to_owned(), value);
    }
}

/// Only what is new: a gateway that is off for a night is one line, not
/// thousands.
fn log_changes(before: Option<&Value>, now: Option<&Value>) {
    let none = json!({});
    let (before, now) = (before.unwrap_or(&none), now.unwrap_or(&none));
    if before == now {
        return;
    }
    if *now == none {
        tracing::info!("the gateway answers everything");
    } else {
        tracing::warn!(missing = %now, "the gateway does not answer everything");
    }
}
