#![allow(clippy::unwrap_used, clippy::expect_used)]

//! What clients write, what models answer and what opens a door is neither
//! logged nor stored, by the gateway or by the agent. Alone in its binary: it
//! listens to everything the process logs, at every level.

mod support;

use std::collections::BTreeSet;
use std::fmt::{self, Write as _};
use std::path::Path;
use std::sync::Mutex;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_ctl::cli::Arguments;
use deceneo_sim::FakeOptions;
use serde_json::{Value, json};
use support::*;
use tracing::field::{Field, Visit};
use tracing::{Event, Metadata, Subscriber, span};

const PROMPT: &str = "sentinel-prompt";
const REPLY: &str = "sentinel-reply";

/// Everything logged by any crate.
static LOGS: Mutex<String> = Mutex::new(String::new());

struct Capture;

struct Line<'a>(&'a mut String);

impl Visit for Line<'_> {
    fn record_debug(&mut self, field: &Field, value: &dyn fmt::Debug) {
        write!(self.0, " {field}={value:?}").unwrap();
    }
}

fn note(target: &str, record: impl FnOnce(&mut Line<'_>)) {
    let mut logs = LOGS.lock().unwrap();
    write!(logs, "{target}").unwrap();
    record(&mut Line(&mut logs));
    logs.push('\n');
}

impl Subscriber for Capture {
    fn enabled(&self, _: &Metadata<'_>) -> bool {
        true
    }
    fn new_span(&self, attributes: &span::Attributes<'_>) -> span::Id {
        let target = attributes.metadata().target();
        note(target, |line| attributes.record(line));
        span::Id::from_u64(1)
    }
    fn record(&self, _: &span::Id, values: &span::Record<'_>) {
        note("", |line| values.record(line));
    }
    fn record_follows_from(&self, _: &span::Id, _: &span::Id) {}
    fn event(&self, event: &Event<'_>) {
        note(event.metadata().target(), |line| event.record(line));
    }
    fn enter(&self, _: &span::Id) {}
    fn exit(&self, _: &span::Id) {}
}

impl log::Log for Capture {
    fn enabled(&self, _: &log::Metadata<'_>) -> bool {
        true
    }
    fn log(&self, record: &log::Record<'_>) {
        let mut logs = LOGS.lock().unwrap();
        writeln!(logs, "{} {}", record.target(), record.args()).unwrap();
    }
    fn flush(&self) {}
}

/// Every file under `dir`, with its name from there.
fn files(dir: &Path, below: &str, found: &mut Vec<(String, Vec<u8>)>) {
    for entry in std::fs::read_dir(dir).unwrap() {
        let entry = entry.unwrap();
        let name = format!("{below}{}", entry.file_name().to_str().unwrap());
        if entry.file_type().unwrap().is_dir() {
            files(&entry.path(), &format!("{name}/"), found);
        } else {
            found.push((name, std::fs::read(entry.path()).unwrap()));
        }
    }
}

fn holds(bytes: &[u8], text: &str) -> bool {
    bytes
        .windows(text.len())
        .any(|part| part == text.as_bytes())
}

#[tokio::test]
async fn call_text_and_keys_never_leave_traces() {
    tracing::subscriber::set_global_default(Capture).unwrap();
    log::set_logger(&Capture).unwrap();
    log::set_max_level(log::LevelFilter::Trace);

    let node = NodeOptions {
        engine: FakeOptions {
            reply_text: Some(REPLY.to_owned()),
            ..NodeOptions::default().engine
        },
        ..NodeOptions::default()
    };
    let mut site = Site::with(SiteOptions {
        nodes: vec![("node-a", node)],
        ..SiteOptions::default()
    })
    .await;
    // The files as they are before anything happens hold some of the secrets:
    // that is what they are for.
    let mut before = Vec::new();
    files(site.dir(), "", &mut before);

    // A cold call, a whole one, one refused by the engine, two by the gateway.
    let body = |model: &str, stream: bool| {
        json!({"model": model, "stream": stream,
               "messages": [{"role": "user", "content": PROMPT}]})
    };
    for stream in [true, false] {
        let answer = Answer::of(site.call("alice", &body("smart", stream))).await;
        assert!(answer.body.contains(REPLY), "{answer:?}");
    }
    let unknown = Answer::of(site.call("alice", &body(PROMPT, true))).await;
    assert_eq!(unknown.status, 404, "{unknown:?}");
    let refused = Answer::of(site.call("mallory", &body("smart", true))).await;
    assert_eq!(refused.status, 401);
    let broken = json!(format!("{PROMPT} is not a call"));
    let broken = Answer::of(site.call("alice", &broken)).await;
    assert_eq!(broken.status, 400, "{broken:?}");
    assert_eq!(site.control_as(Some(PROMPT), "GET", "/").await.status, 401);

    // Everything the operator does.
    let key = site.operator_key.to_str().unwrap().to_owned();
    for command in ["diagnostics", "restart-service"] {
        let order = ["command", command, "--node", "node-a", "--key", &key];
        site.ctl(&order).await.unwrap();
    }
    let mut config = site.config.clone();
    config["version"] = json!(2);
    assert_eq!(site.put_config(&config).await.status, 200);
    let mut invalid = config.clone();
    invalid["version"] = json!(3);
    invalid["clients"][0]["key"] = json!(client_key("alice"));
    assert_eq!(site.put_config(&invalid).await.status, 422);
    let mut lists = String::new();
    for list in ["nodes", "calls", "sessions", "commands", "telemetry"] {
        lists.push_str(&Value::from(site.list(list).await).to_string());
    }

    // The node goes off, and the gateway too, and it starts again.
    let node = site.node().clone();
    node.let_pass_until_power_off().await;
    node.until_off().await;
    site.until_phase("node-a", "off").await;
    site.stop_gateway().await;
    site.start_gateway().await;
    site.finished_calls().await;
    site.stop_gateway().await;

    let private = std::fs::read_to_string(&site.operator_key).unwrap();
    let private: Value = toml::from_str(&private).unwrap();
    let private = private["private_key"].as_str().unwrap().to_owned();
    let private_bytes = STANDARD.decode(&private).unwrap();
    let gateway_key = std::fs::read_to_string(site.dir().join("gateway/key.pem")).unwrap();
    let node_key = std::fs::read_to_string(site.dir().join("node-a/key.pem")).unwrap();
    let line = |pem: &str| pem.lines().nth(1).unwrap().to_owned();
    let text = [PROMPT, REPLY].map(str::to_owned);
    let keys = [
        TOKEN.to_owned(),
        client_key("alice"),
        client_key("mallory"),
        "sentinel-llama-swap-key-of-node-a".to_owned(),
        private,
        format!("{private_bytes:?}"),
        line(&gateway_key),
        line(&node_key),
    ];
    let hashes = [client_key("alice"), client_key("mallory")].map(|key| sha256_hex(&key));

    let logs = std::mem::take(&mut *LOGS.lock().unwrap());
    // It has listened: to both programs, and to what they are made of.
    let targets: BTreeSet<&str> = logs
        .lines()
        .filter_map(|line| line.split([' ', ':']).next())
        .collect();
    for target in ["deceneo_gateway", "deceneo_agent", "reqwest", "tungstenite"] {
        assert!(targets.contains(target), "{targets:?}");
    }
    for said in [
        "gateway started",
        "agent started",
        "shutting_down",
        "configuration replaced",
    ] {
        assert!(logs.contains(said), "not logged: {said}");
    }
    let every = || text.iter().chain(&keys).chain(&hashes);
    for secret in every() {
        let line = logs.lines().find(|line| line.contains(secret.as_str()));
        assert_eq!(line, None, "in the logs: {secret}");
        assert!(!lists.contains(secret.as_str()), "in the lists: {secret}");
    }

    let mut after = Vec::new();
    files(site.dir(), "", &mut after);
    let database = after.iter().find(|(name, _)| name == "gateway/gateway.db");
    let (_, database) = database.unwrap();
    assert!(holds(database, "restart_service"), "the wrong file");
    for (name, bytes) in &after {
        if before
            .iter()
            .any(|(known, was)| known == name && was == bytes)
        {
            continue;
        }
        for secret in text.iter().chain(&keys) {
            assert!(!holds(bytes, secret), "{name} holds {secret}");
        }
        // The configuration in the database has to know the clients.
        let known = name.starts_with("gateway/gateway.db");
        let stranger = sha256_hex(&client_key("mallory"));
        assert!(!holds(bytes, &stranger), "{name}");
        assert!(known || !holds(bytes, &hashes[0]), "{name}");
    }
}

/// Neither do the options of the tool, which a person may print.
#[test]
fn the_tool_takes_no_secret_as_an_option() {
    use clap::CommandFactory;
    let command = Arguments::command();
    let mut names = Vec::new();
    let mut commands = vec![&command];
    while let Some(command) = commands.pop() {
        names.extend(
            command
                .get_arguments()
                .map(|argument| argument.get_id().to_string()),
        );
        commands.extend(command.get_subcommands());
    }
    assert!(names.iter().any(|name| name == "token_file"), "{names:?}");
    for name in ["token", "secret", "password", "private_key"] {
        assert!(!names.iter().any(|known| known == name), "{names:?}");
    }
}
