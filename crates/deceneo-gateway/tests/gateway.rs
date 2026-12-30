#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The whole gateway, started from its settings: what is on which port, which
//! configuration it uses, how it stops.

mod support;

use std::sync::Arc;
use std::time::Duration;

use deceneo_gateway::store::{Outcome, Store};
use deceneo_gateway::{Addresses, Gateway};
use deceneo_proto::SystemClock;
use deceneo_sim::{FakeLlamaSwap, FakeOptions, Usage};
use futures_util::StreamExt;
use rusqlite::Connection;
use serde_json::{Value, json};
use support::machine::{Link, Machine, NODE_KEY, TOKEN, encrypted, link, say_hello, showing};
use support::{Answer, CHAT, FakeWake, config, engine_options, eventually, read_until, within};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::task::JoinHandle;
use tokio::time::{Instant, sleep};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_util::sync::CancellationToken;

/// A gateway that runs until it is told to stop.
struct Running {
    at: Addresses,
    http: reqwest::Client,
    shutdown: CancellationToken,
    running: JoinHandle<anyhow::Result<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.running.abort();
    }
}

async fn try_start(machine: &Machine) -> anyhow::Result<Running> {
    let wake = Arc::new(FakeWake::default());
    let gateway = Gateway::start(machine.settings(), Arc::new(SystemClock), wake).await?;
    let shutdown = CancellationToken::new();
    Ok(Running {
        at: gateway.addresses(),
        http: machine.http(),
        running: tokio::spawn(gateway.run(shutdown.clone())),
        shutdown,
    })
}

async fn start(machine: &Machine) -> Running {
    try_start(machine).await.unwrap()
}

impl Running {
    fn call(&self, body: &Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("https://{}{CHAT}", self.at.clients))
            .bearer_auth("key-alice")
            .body(body.to_string())
    }

    fn control(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        let url = format!("http://{}{path}", self.at.control);
        let method = method.parse().unwrap();
        self.http.request(method, url).bearer_auth(TOKEN)
    }

    async fn nodes(&self) -> Value {
        Answer::of(self.control("GET", "/control/v1/nodes"))
            .await
            .json()
    }

    /// Connects the agent of node-a, whose engine is ready.
    async fn agent(&self, machine: &Machine) -> Link {
        let identity = machine.ca.issue(&["node-a"], Usage::Client);
        let mut link = link(self.at.agents, showing(&machine.ca, Some(&identity)))
            .await
            .unwrap();
        say_hello(&mut link, "node-a").await;
        let ready = json!({"type": "inference", "ready": true, "models": [], "in_flight": 0});
        support::machine::tell(&mut link, &ready).await;
        eventually("the node is ready", || async {
            self.nodes().await["nodes"][0]["ready"] == true
        })
        .await;
        link
    }

    async fn stop(mut self) -> anyhow::Result<()> {
        self.shutdown.cancel();
        within(&mut self.running).await.unwrap()
    }
}

async fn engine(tokens: usize, token_delay: Duration) -> FakeLlamaSwap {
    FakeLlamaSwap::start(FakeOptions {
        tokens,
        token_delay,
        api_key: Some(NODE_KEY.to_owned()),
        ..engine_options()
    })
    .await
}

fn streaming() -> Value {
    json!({"model": "smart", "messages": [], "stream": true})
}

fn versioned(engine: &FakeLlamaSwap, version: u64) -> Value {
    let mut config = config(&[("node-a", engine.url())]);
    config["version"] = json!(version);
    config
}

fn outcomes(calls: &[deceneo_gateway::store::CallRecord]) -> Vec<Outcome> {
    let mut outcomes: Vec<Outcome> = calls.iter().map(|call| call.outcome).collect();
    outcomes.reverse();
    outcomes
}

/// Whoever finds one port does not find what is on the others.
#[tokio::test]
async fn each_port_serves_its_own_paths_and_no_others() {
    let engine = engine(3, Duration::ZERO).await;
    let machine = Machine::new(&versioned(&engine, 0));
    let gateway = start(&machine).await;
    let _agent = gateway.agent(&machine).await;
    let answer = Answer::of(gateway.call(&streaming())).await;
    assert_eq!(answer.status, 200, "{}", answer.body);

    let node = machine.ca.issue(&["node-a"], Usage::Client);
    let ports = [
        ("clients", gateway.at.clients, "key-alice"),
        ("agents", gateway.at.agents, TOKEN),
        ("control", gateway.at.control, TOKEN),
    ];
    for (method, path, owner) in [
        ("GET", "/v1/models", "clients"),
        ("POST", "/v1/chat/completions", "clients"),
        ("GET", "/agent/v1", "agents"),
        ("GET", "/healthz", "control"),
        ("GET", "/control/v1/nodes", "control"),
        ("PUT", "/control/v1/config", "control"),
        ("GET", "/", "nobody"),
    ] {
        for (name, addr, secret) in ports {
            let request = format!(
                "{method} {path} HTTP/1.1\r\nhost: x\r\nauthorization: Bearer {secret}\r\n\
                 content-length: 0\r\nconnection: close\r\n\r\n"
            );
            let mut answer = String::new();
            if name == "control" {
                let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                within(stream.read_to_string(&mut answer)).await.unwrap();
            } else {
                let tls = showing(&machine.ca, Some(&node));
                let mut stream = encrypted(addr, tls).await.unwrap();
                stream.write_all(request.as_bytes()).await.unwrap();
                within(stream.read_to_string(&mut answer)).await.unwrap();
            }
            let missing = answer.starts_with("HTTP/1.1 404 ");
            assert_eq!(missing, name != owner, "{path} on {name}: {answer}");
        }
    }
    gateway.stop().await.unwrap();
}

/// What the operator has changed is still there after a restart, and the file
/// has the last word only with a higher number.
#[tokio::test]
async fn the_configuration_in_force_outlives_a_restart() {
    let engine = engine(3, Duration::ZERO).await;
    let machine = Machine::new(&versioned(&engine, 1));
    let put = |gateway: &Running, version| {
        let config = versioned(&engine, version).to_string();
        gateway.control("PUT", "/control/v1/config").body(config)
    };
    /// A stale version is a way to ask for the one in force.
    async fn active(request: reqwest::RequestBuilder) -> Value {
        Answer::of(request).await.json()["error"]["active_version"].clone()
    }

    let gateway = start(&machine).await;
    assert_eq!(active(put(&gateway, 0)).await, 1);
    assert_eq!(Answer::of(put(&gateway, 5)).await.status, 200);
    gateway.stop().await.unwrap();

    let gateway = start(&machine).await;
    assert_eq!(active(put(&gateway, 0)).await, 5);
    gateway.stop().await.unwrap();

    machine.configure(&versioned(&engine, 6));
    let gateway = start(&machine).await;
    assert_eq!(active(put(&gateway, 0)).await, 6);
    // Used, and not saved: the file is there for that.
    assert_eq!(Answer::of(put(&gateway, 6)).await.status, 409);
    gateway.stop().await.unwrap();
}

/// The agents hear of a change of the timeouts without reconnecting.
#[tokio::test]
async fn a_change_of_the_policy_reaches_the_agents() {
    let engine = engine(3, Duration::ZERO).await;
    let machine = Machine::new(&versioned(&engine, 1));
    let gateway = start(&machine).await;
    let mut agent = gateway.agent(&machine).await;
    let mut config = versioned(&engine, 2);
    config["policy"]["idle_timeout_s"] = json!(77);
    let put = gateway.control("PUT", "/control/v1/config");
    assert_eq!(Answer::of(put.body(config.to_string())).await.status, 200);
    let mut told = Vec::new();
    while told.last() != Some(&json!(77)) {
        let Some(Ok(Frame::Text(text))) = within(agent.next()).await else {
            panic!("the connection is over");
        };
        let message: Value = serde_json::from_str(text.as_str()).unwrap();
        assert_eq!(message["type"], "welcome");
        told.push(message["idle_timeout_s"].clone());
    }
    assert_eq!(told, [json!(900), json!(77)]);
    gateway.stop().await.unwrap();
}

#[tokio::test]
async fn stopping_lets_calls_finish_and_tells_those_who_wait() {
    let engine = engine(20, Duration::from_millis(15)).await;
    let machine = Machine::new(&versioned(&engine, 0));
    machine.write_settings("commit_stream_after_ms = 20");
    let gateway = start(&machine).await;
    let mut agent = gateway.agent(&machine).await;
    let mut served = gateway.call(&streaming()).send().await.unwrap();
    let start_of_it = read_until(&mut served, "tok0").await;
    assert!(!start_of_it.contains("[DONE]"));
    // One has its 200 already, the other has nothing yet.
    let mut waiting = gateway.call(&streaming()).send().await.unwrap();
    assert_eq!(waiting.status(), 200);
    let whole = json!({"model": "smart", "messages": []});
    let refused = tokio::spawn(Answer::of(gateway.call(&whole)));
    eventually("both wait", || async {
        gateway.nodes().await["waiting_calls"] == 2
    })
    .await;

    let (clients, control) = (gateway.at.clients, gateway.at.control);
    gateway.shutdown.cancel();
    let refused = refused.await.unwrap();
    assert_eq!(refused.status, 503, "{}", refused.body);
    assert_eq!(refused.json()["error"]["code"], "gateway_stopping");
    read_until(&mut waiting, "gateway_stopping").await;
    for port in [clients, control] {
        let connection = tokio::net::TcpStream::connect(port).await;
        assert!(connection.is_err(), "the port is still open");
    }
    read_until(&mut served, "data: [DONE]").await;
    gateway.stop().await.unwrap();

    // The agent is told that the gateway goes, not that it did wrong.
    loop {
        match within(agent.next()).await {
            Some(Ok(Frame::Close(Some(frame)))) => {
                assert_eq!(u16::from(frame.code), 1001);
                break;
            }
            Some(Ok(_)) => {}
            other => panic!("not told: {other:?}"),
        }
    }
    let store = Store::open(&machine.file("gateway.db")).unwrap();
    let calls = store.recent_calls(10).await.unwrap();
    assert_eq!(
        outcomes(&calls),
        [
            Outcome::Ok,
            Outcome::GatewayRestarted,
            Outcome::GatewayRestarted
        ]
    );
    assert_eq!(calls[2].tokens_out, Some(20));
}

#[tokio::test]
async fn a_call_that_does_not_finish_is_ended_and_its_client_told() {
    let engine = engine(1_000, Duration::from_millis(5)).await;
    let machine = Machine::new(&versioned(&engine, 0));
    machine.write_settings("[limits]\nstop_timeout_ms = 100");
    let gateway = start(&machine).await;
    let _agent = gateway.agent(&machine).await;
    let mut served = gateway.call(&streaming()).send().await.unwrap();
    read_until(&mut served, "tok0").await;
    let since = Instant::now();
    gateway.shutdown.cancel();
    let rest = read_until(&mut served, "gateway_stopping").await;
    assert!(!rest.contains("[DONE]"), "{rest}");
    assert!(since.elapsed() >= Duration::from_millis(100));
    gateway.stop().await.unwrap();
    eventually("the engine is free", || async { engine.in_flight() == 0 }).await;

    let store = Store::open(&machine.file("gateway.db")).unwrap();
    let calls = store.recent_calls(10).await.unwrap();
    assert_eq!(outcomes(&calls), [Outcome::GatewayRestarted]);
    assert!(calls[0].finished_at.is_some());
}

/// Whatever is in the queue of the database when the gateway is told to stop
/// gets there, even if the disk has to be waited for.
#[tokio::test]
async fn the_database_is_written_to_the_end() {
    let engine = engine(3, Duration::ZERO).await;
    let machine = Machine::new(&versioned(&engine, 0));
    let gateway = start(&machine).await;
    let agent = gateway.agent(&machine).await;
    let other = Connection::open(machine.file("gateway.db")).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    let answer = Answer::of(gateway.call(&streaming())).await;
    assert_eq!(answer.status, 200);
    // Nothing else to wait for: only the database can keep it.
    drop(agent);
    eventually("the node is gone", || async {
        gateway.nodes().await["nodes"][0]["ready"] == false
    })
    .await;
    gateway.shutdown.cancel();
    sleep(Duration::from_millis(100)).await;
    assert!(!gateway.running.is_finished(), "it has given up");
    other.execute_batch("COMMIT").unwrap();
    gateway.stop().await.unwrap();

    let store = Store::open(&machine.file("gateway.db")).unwrap();
    let calls = store.recent_calls(10).await.unwrap();
    assert_eq!(outcomes(&calls), [Outcome::Ok]);
}

/// Started twice by mistake: the second one must not declare the calls of the
/// first one over, which it does with those it finds in the database.
#[tokio::test]
async fn a_second_gateway_does_not_touch_the_calls_of_the_first() {
    let engine = engine(1_000, Duration::from_millis(5)).await;
    let machine = Machine::new(&versioned(&engine, 0));
    let gateway = start(&machine).await;
    let _agent = gateway.agent(&machine).await;
    let mut served = gateway.call(&streaming()).send().await.unwrap();
    read_until(&mut served, "tok0").await;

    let mut settings = machine.settings();
    settings.control.listen = gateway.at.control;
    let wake = Arc::new(FakeWake::default());
    let second = Gateway::start(settings, Arc::new(SystemClock), wake).await;
    let error = format!("{:#}", second.err().expect("two of them"));
    assert!(error.contains("the port of the control"), "{error}");
    let calls = Answer::of(gateway.control("GET", "/control/v1/calls")).await;
    assert_eq!(calls.json()["calls"][0]["outcome"], "pending");
}

#[tokio::test]
async fn what_cannot_be_used_is_said_by_name() {
    let engine = engine(3, Duration::ZERO).await;
    let machine = Machine::new(&versioned(&engine, 0));
    let mut clear_text = versioned(&engine, 0);
    clear_text["nodes"][0]["llama_swap_url"] = json!("http://203.0.113.1:8080");
    let good = |name: &str| std::fs::read_to_string(machine.file(name)).unwrap();
    let (token, config) = (good("token"), good("config.toml"));
    for (file, text, mode, reason) in [
        ("token", &token[1..], 0o600, "at least 32 characters"),
        ("token", &*token, 0o644, "every user of this machine"),
        ("node-a.key", NODE_KEY, 0o604, "every user of this machine"),
        ("node-a.key", "two\nlines", 0o600, "node-a"),
        ("key.pem", "nothing", 0o600, "[clients]"),
        ("ca.pem", "nothing", 0o644, "ca.pem"),
        ("config.toml", "version = 1", 0o644, "config.toml"),
        (
            "config.toml",
            &toml::to_string(&clear_text).unwrap(),
            0o644,
            "in clear",
        ),
    ] {
        let before = good(file);
        machine.write(file, text, mode);
        let error = try_start(&machine).await.err().expect(reason);
        let error = format!("{error:#}");
        assert!(error.contains(reason), "{reason}: {error}");
        for secret in [&token[1..], NODE_KEY] {
            assert!(!error.contains(secret), "{error}");
        }
        let mode = if file.ends_with("toml") { 0o644 } else { 0o600 };
        machine.write(file, &before, mode);
    }
    assert_eq!(config, good("config.toml"));
    // Nothing was wrong with the rest.
    start(&machine).await.stop().await.unwrap();
}
