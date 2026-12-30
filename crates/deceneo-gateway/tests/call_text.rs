#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What clients write and models answer is neither logged nor stored. Alone
//! in its binary: it listens to everything the process logs.

mod support;

use std::fmt::{self, Write as _};
use std::sync::Mutex;
use std::time::Duration;

use axum::http::StatusCode;
use axum::response::IntoResponse;
use deceneo_gateway::store::Outcome;
use deceneo_sim::{FakeLlamaSwap, FakeOptions};
use serde_json::json;
use support::*;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};

const PROMPT: &str = "sentinel-prompt";
const REPLY: &str = "sentinel-reply";

/// Everything logged by any crate, at every level.
static LOGS: Mutex<String> = Mutex::new(String::new());

struct Capture;

struct Line<'a>(&'a mut String);

impl Visit for Line<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        write!(self.0, " {field}={value:?}").unwrap();
    }
}

/// `tracing`: this crate, hyper-util.
impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attributes: &span::Attributes<'_>) -> span::Id {
        let mut logs = LOGS.lock().unwrap();
        write!(logs, "span {}", attributes.metadata().target()).unwrap();
        attributes.record(&mut Line(&mut logs));
        logs.push('\n');
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, values: &span::Record<'_>) {
        values.record(&mut Line(&mut LOGS.lock().unwrap()));
    }
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        let mut logs = LOGS.lock().unwrap();
        write!(logs, "tracing {}", event.metadata().target()).unwrap();
        event.record(&mut Line(&mut logs));
        logs.push('\n');
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

/// `log`: reqwest, tungstenite.
impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        let mut logs = LOGS.lock().unwrap();
        writeln!(logs, "log {} {}", record.target(), record.args()).unwrap();
    }
    fn flush(&self) {}
}

fn body(model: &str, stream: bool) -> String {
    let messages = json!([{"role": "user", "content": PROMPT}]);
    json!({"model": model, "messages": messages, "stream": stream}).to_string()
}

#[tokio::test]
async fn call_text_never_logged() {
    tracing::subscriber::set_global_default(Capture).unwrap();
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    let engine = FakeLlamaSwap::start(FakeOptions {
        reply_text: Some(REPLY.to_owned()),
        token_delay: Duration::from_millis(20),
        ..engine_options()
    })
    .await;
    // Never done before it is cut.
    let slow = FakeLlamaSwap::start(FakeOptions {
        models: vec!["model-c".to_owned()],
        reply_text: Some(REPLY.to_owned()),
        token_delay: Duration::from_millis(50),
        tokens: 1000,
        ..FakeOptions::default()
    })
    .await;
    // Its streams stop as if they were over, without saying so.
    let abrupt = ScriptedEngine::start(|_| {
        let stream = [("content-type", "text/event-stream")];
        (stream, format!("data: {{\"text\":\"{REPLY}\"}}\n\n")).into_response()
    })
    .await;
    // Its refusals repeat what they were sent, as some engines do.
    let refusing = ScriptedEngine::start(|_| {
        let message = format!("cannot read {PROMPT}");
        let body = json!({"error": {"message": message}}).to_string();
        (StatusCode::BAD_REQUEST, body).into_response()
    })
    .await;
    let mut nodes = config(&[
        ("node-a", engine.url()),
        ("node-b", refusing.url.clone()),
        ("node-c", slow.url()),
        ("node-d", abrupt.url.clone()),
    ]);
    let models = nodes["models"].as_array_mut().unwrap();
    models.push(json!({"id": "model-c"}));
    models.push(json!({"id": "model-d"}));
    let models = ["model-a", "model-b", "model-c", "model-d"];
    for (index, model) in models.iter().enumerate() {
        nodes["nodes"][index]["models"] = json!([model]);
    }
    let mut setup = Setup::new(nodes);
    setup.node_keys = node_keys(&[("node-a", "node-secret")]);
    setup.api.commit_stream_after = Duration::from_millis(10);
    let gateway = setup.start().await;
    let _a = gateway.online("node-a", "boot-1").await;
    let _b = gateway.online("node-b", "boot-1").await;
    let _c = gateway.online("node-c", "boot-1").await;
    let _d = gateway.online("node-d", "boot-1").await;

    // Answered, whole and streamed, on every path that generates.
    for path in [CHAT, "/v1/completions", "/v1/responses", MESSAGES] {
        for stream in [false, true] {
            let answer = Answer::of(gateway.post(path, "alice", body("smart", stream))).await;
            assert_eq!(answer.status, 200);
            assert!(answer.body.contains(REPLY), "{answer:?}");
        }
    }
    // Refused by the engine, before and after the stream has started.
    for stream in [false, true] {
        let answer = Answer::of(gateway.post(CHAT, "alice", body("small", stream))).await;
        assert!(answer.body.contains(PROMPT));
    }
    // Refused by the gateway.
    for (text, status) in [
        (format!("not JSON: {PROMPT}"), 400),
        (body(PROMPT, false), 404),
        (body("smart", false).replacen("model", "module", 1), 400),
    ] {
        let answer = Answer::of(gateway.post(CHAT, "alice", text)).await;
        assert_eq!(answer.status, status);
        assert!(!answer.body.contains(PROMPT));
    }
    // Interrupted by the node, before and after the first byte.
    let mut stream = within(gateway.post(CHAT, "alice", body("model-c", true)).send())
        .await
        .unwrap();
    read_until(&mut stream, REPLY).await;
    slow.set_ready(false);
    while within(stream.chunk()).await.unwrap().is_some() {}
    let answer = Answer::of(gateway.post(CHAT, "alice", body("model-c", false))).await;
    assert_eq!(answer.status, 503);

    // Over without its last event: the client and the log are told.
    let answer = Answer::of(gateway.post(CHAT, "alice", body("model-d", true))).await;
    assert!(answer.complete && answer.body.contains(REPLY));
    assert!(answer.body.contains("answer_cut"));

    let records = gateway.records().await;
    assert_eq!(records.len(), 13);
    let count = |outcome| records.iter().filter(|r| r.outcome == outcome).count();
    assert_eq!(count(Outcome::Ok), 8);
    assert_eq!(count(Outcome::AnswerCut), 1);
    assert_eq!(count(Outcome::UpstreamError(400)), 2);
    assert_eq!(count(Outcome::NodeLost), 2);

    // The database, with its journal: nothing has been cleaned up yet.
    let db = gateway.db();
    let mut stored = Vec::new();
    for file in std::fs::read_dir(db.parent().unwrap()).unwrap() {
        stored.extend(std::fs::read(file.unwrap().path()).unwrap());
    }
    let stored = String::from_utf8_lossy(&stored);
    let logs = LOGS.lock().unwrap();
    // They are the right files, and the right logs.
    assert!(stored.contains(&records[0].id) && stored.contains(CHAT));
    for source in [
        "tracing deceneo_gateway::proxy",
        "tracing hyper_util::client",
        "log reqwest::connect",
    ] {
        assert!(logs.contains(source), "nothing from {source}");
    }
    let mut warnings = logs
        .lines()
        .filter(|line| line.contains("without its last event"));
    let warning = warnings.next().unwrap();
    for part in [&records[12].id, "node-d", "model-d"] {
        assert!(warning.contains(part), "{warning}");
    }
    assert_eq!(warnings.next(), None);
    for secret in [PROMPT, REPLY, "key-alice", "node-secret"] {
        assert!(!stored.contains(secret), "{secret} is in the database");
        let line = logs.lines().find(|line| line.contains(secret));
        assert_eq!(line, None, "{secret} was logged");
    }
}
