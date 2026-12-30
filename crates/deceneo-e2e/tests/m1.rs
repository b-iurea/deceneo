#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Milestone 1, from one end to the other: a client calls, a node that is off
//! wakes up, answers and goes off again.

mod support;

use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_ctl::Failure;
use deceneo_proto::{
    Action, Clock, Command, NodeId, Service, SignedCommand, SystemClock, UnixMs, sign,
};
use deceneo_sim::{Authority, FakeOptions, Usage, trusting};
use ed25519_dalek::SigningKey;
use serde_json::{Value, json};
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::pki_types::ServerName;

fn mentions(calls: &[Value], outcome: &str) -> usize {
    let same = |call: &&Value| call["outcome"] == outcome;
    calls.iter().filter(same).count()
}

/// The reason all of this exists.
#[tokio::test]
async fn cold_call_wakes_node_and_answers() {
    let node = NodeOptions {
        engine: FakeOptions {
            load_time: Duration::from_millis(60),
            ..NodeOptions::default().engine
        },
        boot_time: Duration::from_millis(300),
        ..NodeOptions::default()
    };
    let site = Site::with(SiteOptions {
        nodes: vec![("node-a", node)],
        ..SiteOptions::default()
    })
    .await;
    assert!(!site.node().is_on());
    let answer = site.chat().await;
    assert!(answer.is_whole(), "{answer:?}");
    let states = answer.states();
    assert_eq!(states.first().unwrap(), "waking", "{states:?}");
    assert_eq!(states.last().unwrap(), "loading", "{states:?}");
    assert_eq!(site.node().boots(), 1);
    // Called by the name llama-swap knows.
    assert_eq!(site.node().engine().requests()[0].model, UPSTREAM);

    let calls = site.finished_calls().await;
    assert_eq!(calls.len(), 1);
    for (field, expected) in [
        ("client", json!("alice")),
        ("requested", json!("smart")),
        ("model", json!("qwen4-35b")),
        ("node", json!("node-a")),
        ("cold_start", json!(true)),
        ("tokens_out", json!(3)),
        ("outcome", json!("ok")),
    ] {
        assert_eq!(calls[0][field], expected, "{field}: {}", calls[0]);
    }
    assert!(calls[0]["tokens_in"].as_u64().unwrap() > 0);

    // The next one finds everything ready, once the agent has said so.
    site.until_loaded("node-a").await;
    let answer = site.chat().await;
    assert!(answer.is_whole(), "{answer:?}");
    let calls = site.finished_calls().await;
    assert_eq!(calls[0]["cold_start"], false);
    assert_eq!(site.wol.packets().len(), 1);
}

#[tokio::test]
async fn node_powers_off_when_idle() {
    let site = Site::new().await;
    let node = site.node();
    assert!(site.chat().await.is_whole());
    // Each call starts the count again.
    for _ in 0..3 {
        node.let_pass(IDLE - Duration::from_secs(60));
        assert!(site.chat().await.is_whole());
    }
    assert_eq!((node.boots(), node.power_offs()), (1, 0));

    node.let_pass_until_power_off().await;
    node.until_off().await;
    site.until_phase("node-a", "off").await;
    let sessions = site.list("sessions").await;
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert!(sessions[0]["ended_at"].is_i64(), "{sessions:?}");
    assert_eq!(node.power_offs(), 1);
    // Nobody wakes it without a reason.
    assert_eq!(site.wol.packets().len(), 1);
}

/// The call comes when it is too late to stop the shutdown: it waits for the
/// machine to be off, wakes it, and never knows.
#[tokio::test]
async fn call_during_shutdown_is_served_after_restart() {
    // The first packet is lost, because it finds the machine still on: there
    // must be another soon.
    let site = Site::with(SiteOptions {
        wol_interval_s: 1,
        ..SiteOptions::default()
    })
    .await;
    let node = site.node();
    assert!(site.chat().await.is_whole());
    node.hold();
    node.let_pass_until_power_off().await;
    site.until_phase("node-a", "shutting_down").await;
    let before = node.engine();
    let packets = site.wol.packets().len();
    let call = site.spawn_chat();
    eventually("the gateway wants it back", || async {
        site.wol.packets().len() > packets
    })
    .await;
    assert_eq!(node.boots(), 1);
    node.release();
    let answer = call.await.unwrap();
    assert!(answer.is_whole(), "{answer:?}");
    assert_eq!(node.boots(), 2);
    assert_eq!(before.requests().len(), 1);
    assert_eq!(node.engine().requests().len(), 1);
    let calls = site.finished_calls().await;
    assert_eq!(mentions(&calls, "ok"), 2, "{calls:?}");
    assert_eq!(calls[0]["cold_start"], true);
    assert_eq!(site.list("sessions").await.len(), 2);
}

/// A machine is on long before it can answer.
#[tokio::test]
async fn agent_connected_before_llama_swap_ready_waits() {
    let node = NodeOptions {
        boot_time: Duration::from_millis(300),
        engine_ready: false,
        ..NodeOptions::default()
    };
    let site = Site::with(SiteOptions {
        nodes: vec![("node-a", node)],
        ..SiteOptions::default()
    })
    .await;
    let call = site.spawn_chat();
    site.until_phase("node-a", "online").await;
    let view = site.node_view("node-a").await.unwrap();
    assert_eq!(view["ready"], false);
    let engine = site.node().engine();
    assert!(engine.requests().is_empty());
    assert!(!call.is_finished());

    engine.set_ready(true);
    let answer = call.await.unwrap();
    assert!(answer.is_whole(), "{answer:?}");
    assert_eq!(answer.states()[..2], ["waking", "connected"]);
    assert_eq!(engine.requests().len(), 1);
}

/// The outcome the gateway has recorded for a command.
async fn outcome(site: &Site, id: &str) -> Value {
    eventually("the command has an outcome", || async {
        let commands = site.list("commands").await;
        let command = commands.iter().find(|command| command["command_id"] == id);
        command.is_some_and(|command| {
            ["succeeded", "failed", "rejected"].contains(&command["status"].as_str().unwrap())
        })
    })
    .await;
    let commands = site.list("commands").await;
    let command = commands.into_iter().find(|c| c["command_id"] == id);
    command.unwrap()
}

/// The private key in the file `keygen` has written.
fn operator_key(site: &Site) -> SigningKey {
    let text = std::fs::read_to_string(&site.operator_key).unwrap();
    let file: Value = toml::from_str(&text).unwrap();
    let bytes = STANDARD.decode(file["private_key"].as_str().unwrap());
    SigningKey::from_bytes(&bytes.unwrap().try_into().unwrap())
}

fn restart(id: &str, node: &str) -> Command {
    let now = SystemClock.now();
    Command {
        command_id: id.to_owned(),
        node_id: NodeId::new(node).unwrap(),
        issued_at: now,
        expires_at: UnixMs(now.0 + 60_000),
        action: Action::RestartService {
            service: Service::LlamaSwap,
        },
    }
}

#[tokio::test]
async fn signed_command_runs_and_tampered_is_rejected() {
    let site = Site::new().await;
    let node = site.node();
    site.wake("node-a").await;
    let key = site.operator_key.to_str().unwrap();

    let order = [
        "command",
        "restart-service",
        "--node",
        "node-a",
        "--key",
        key,
    ];
    let printed = site.ctl(&order).await.unwrap();
    assert!(printed.contains("Done."), "{printed}");
    assert_eq!(node.restarts(), 1);
    let commands = site.list("commands").await;
    assert_eq!(commands[0]["status"], "succeeded", "{commands:?}");
    assert_eq!(commands[0]["action"], "restart_service");

    let operator = operator_key(&site);
    let send = async |command: &SignedCommand| {
        let body = json!({"node": "node-a", "command": command});
        let answer = site.control("POST", "/control/v1/commands", &body).await;
        assert_eq!(answer.status, 202, "{}", answer.body);
    };
    // One byte of it: the time until which it is good.
    let mut tampered = sign(&restart("tampered", "node-a"), "operator", &operator);
    let mut payload = STANDARD.decode(&tampered.payload).unwrap();
    let text = String::from_utf8(payload.clone()).unwrap();
    let digit = text.find("\"expires_at\":").unwrap() + "\"expires_at\":".len() + 12;
    payload[digit] = if payload[digit] == b'9' { b'8' } else { b'9' };
    tampered.payload = STANDARD.encode(payload);
    send(&tampered).await;
    let rejected = outcome(&site, "tampered").await;
    assert_eq!(rejected["status"], "rejected", "{rejected}");

    // Good, and for somebody else.
    send(&sign(
        &restart("elsewhere", "node-b"),
        "operator",
        &operator,
    ))
    .await;
    let rejected = outcome(&site, "elsewhere").await;
    assert_eq!(rejected["status"], "rejected", "{rejected}");

    // Signed by who may not.
    let stranger = SigningKey::from_bytes(&[9; 32]);
    send(&sign(&restart("stranger", "node-a"), "operator", &stranger)).await;
    let rejected = outcome(&site, "stranger").await;
    assert_eq!(rejected["status"], "rejected", "{rejected}");

    // The same one twice.
    let twice = sign(&restart("twice", "node-a"), "operator", &operator);
    send(&twice).await;
    assert_eq!(outcome(&site, "twice").await["status"], "succeeded");
    assert_eq!(node.restarts(), 2);
    send(&twice).await;

    // And the operator is told, in words.
    let refused = site
        .ctl(&["command", "shutdown", "--node", "node-b", "--key", key])
        .await
        .unwrap_err();
    assert!(matches!(refused, Failure::Error(_)), "{refused}");
    let off = ["command", "shutdown", "--node", "node-a", "--key", key];
    site.ctl(&off).await.unwrap();
    node.until_off().await;
    site.until_phase("node-a", "off").await;
    assert_eq!((node.restarts(), node.power_offs()), (2, 1));
}

#[tokio::test]
async fn agent_without_valid_certificate_is_refused() {
    let site = Site::with(SiteOptions {
        nodes: vec![
            ("node-a", NodeOptions::default()),
            // Stays off: whoever has its certificate must not pass for it.
            ("node-b", NodeOptions::default()),
        ],
        ..SiteOptions::default()
    })
    .await;
    let stranger = Authority::new("stranger");
    for (case, identity) in [
        (
            "another authority",
            stranger.issue(&["node-a"], Usage::Client),
        ),
        ("another node", site.ca.issue(&["node-b"], Usage::Client)),
        (
            "not for a client",
            site.ca.issue(&["node-a"], Usage::Server),
        ),
        ("no name", site.ca.issue(&["127.0.0.1"], Usage::Client)),
    ] {
        site.show_certificate("node-a", &identity);
        if !site.node().is_on() {
            site.ctl(&["wake", "--node", "node-a"]).await.unwrap();
            eventually("the machine is on", || async { site.node().is_on() }).await;
        } else {
            // The agent reads its certificate when it starts.
            site.node().restart().await;
        }
        // The third attempt means that two have been turned down.
        let before = site.attempts();
        eventually("the agent has tried several times", || async {
            site.attempts() >= before + 3
        })
        .await;
        let view = site.node_view("node-a").await.unwrap();
        assert_eq!(view["phase"], "waking", "{case}");
        let view = site.node_view("node-b").await.unwrap();
        assert_eq!(view["phase"], "off", "{case}");
        assert!(site.list("sessions").await.is_empty(), "{case}");
    }

    let good = site.ca.issue(&["node-a"], Usage::Client);
    site.show_certificate("node-a", &good);
    site.node().restart().await;
    site.until_ready("node-a").await;
    assert!(site.chat().await.is_whole());
}

#[tokio::test]
async fn control_api_requires_token() {
    let site = Site::new().await;
    for (method, path) in [
        ("GET", "/control/v1/nodes"),
        ("GET", "/control/v1/calls"),
        ("GET", "/control/v1/sessions"),
        ("GET", "/control/v1/commands"),
        ("POST", "/control/v1/commands"),
        ("POST", "/control/v1/nodes/node-a/wake"),
        ("POST", "/control/v1/nodes/node-a/keep-awake"),
        ("PUT", "/control/v1/config"),
        ("GET", "/control/v1/nothing"),
    ] {
        for token in [None, Some("wrong"), Some(&client_key("alice"))] {
            let answer = site.control_as(token, method, path).await;
            assert_eq!(answer.status, 401, "{method} {path}: {}", answer.body);
        }
    }
    assert_eq!(site.control_as(None, "GET", "/healthz").await.status, 200);
    assert_eq!(site.list("nodes").await.len(), 1);
    assert!(site.wol.packets().is_empty());
}

#[tokio::test]
async fn config_put_applies_without_restart_and_rejects_stale_version() {
    let site = Site::new().await;
    assert!(site.chat().await.is_whole());
    let call = |client| site.call(client, &streaming());
    assert_eq!(Answer::of(call("bob")).await.status, 401);

    // Bob in, Alice out.
    let mut config = site.config.clone();
    config["version"] = json!(2);
    config["clients"][0]["id"] = json!("bob");
    config["clients"][0]["key_sha256"] = json!(sha256_hex(&client_key("bob")));
    let answer = site.put_config(&config).await;
    assert_eq!(answer.status, 200, "{}", answer.body);
    assert!(Answer::of(call("bob")).await.is_whole());
    assert_eq!(Answer::of(call("alice")).await.status, 401);
    assert_eq!(site.node().boots(), 1);

    for stale in [0, 1, 2] {
        let mut old = site.config.clone();
        old["version"] = json!(stale);
        let answer = site.put_config(&old).await;
        assert_eq!(answer.status, 409, "{}", answer.body);
        assert_eq!(answer.json()["error"]["active_version"], 2);
    }
    assert!(Answer::of(call("bob")).await.is_whole());
    assert_eq!(Answer::of(call("alice")).await.status, 401);
}

/// The configuration is the one in force before, and a node that is on is
/// recognised: it is not woken, and its session goes on.
#[tokio::test]
async fn calls_work_after_gateway_restart() {
    let mut site = Site::new().await;
    assert!(site.chat().await.is_whole());
    let mut config = site.config.clone();
    config["version"] = json!(2);
    config["aliases"]["clever"] = json!({"model": "qwen4-35b"});
    assert_eq!(site.put_config(&config).await.status, 200);

    site.stop_gateway().await;
    site.start_gateway().await;
    let mut body = streaming();
    body["model"] = json!("clever");
    let answer = Answer::of(site.call("alice", &body)).await;
    assert!(answer.is_whole(), "{answer:?}");
    assert_eq!(site.wol.packets().len(), 1);
    assert_eq!((site.node().boots(), site.node().power_offs()), (1, 0));
    let calls = site.finished_calls().await;
    assert_eq!(mentions(&calls, "ok"), 2, "{calls:?}");
    let sessions = site.list("sessions").await;
    assert_eq!(sessions.len(), 1, "{sessions:?}");
    assert_eq!(sessions[0]["ended_at"], Value::Null);
}

/// A laptop that is closed in the middle of an answer must not keep the node
/// for itself.
#[tokio::test]
async fn a_client_that_stops_reading_frees_the_node() {
    let node = NodeOptions {
        engine: FakeOptions {
            // 32 MB, more than what fits in the buffers of all the connections on
            // the way.
            tokens: 500,
            reply_text: Some("x".repeat(64 * 1024)),
            ..NodeOptions::default().engine
        },
        ..NodeOptions::default()
    };
    let site = Site::with(SiteOptions {
        nodes: vec![("node-a", node)],
        limits: "write_timeout_ms = 200".to_owned(),
        ..SiteOptions::default()
    })
    .await;
    site.wake("node-a").await;
    let engine = site.node().engine();

    let tcp = TcpStream::connect(site.clients_address()).await.unwrap();
    let connector = TlsConnector::from(Arc::new(trusting(&[&site.ca])));
    let name = ServerName::try_from("127.0.0.1").unwrap();
    let mut client = connector.connect(name, tcp).await.unwrap();
    let body = streaming().to_string();
    let request = format!(
        "POST {CHAT} HTTP/1.1\r\nhost: gateway\r\nauthorization: Bearer {}\r\n\
         content-length: {}\r\n\r\n{body}",
        client_key("alice"),
        body.len()
    );
    client.write_all(request.as_bytes()).await.unwrap();
    let mut first = [0; 1024];
    within("the answer begins", client.read(&mut first))
        .await
        .unwrap();
    // It begins with the states of the wait: the node may not have it yet.
    eventually("the node is busy", || async { engine.in_flight() == 1 }).await;

    eventually("the node is free", || async { engine.in_flight() == 0 }).await;
    let calls = site.finished_calls().await;
    assert_eq!(calls[0]["outcome"], "client_gone", "{calls:?}");
    // The client is still there, and still does not read.
    drop(client);
}

/// The operator does not wait for the answers under way. Whoever has read
/// half of one is told so, and so is the operator.
#[tokio::test]
async fn a_forced_shutdown_in_the_middle_of_an_answer_is_told() {
    let node = NodeOptions {
        engine: FakeOptions {
            token_delay: Duration::from_millis(20),
            tokens: 10_000,
            ..NodeOptions::default().engine
        },
        ..NodeOptions::default()
    };
    let site = Site::with(SiteOptions {
        nodes: vec![("node-a", node)],
        ..SiteOptions::default()
    })
    .await;
    site.wake("node-a").await;
    let call = site.call("alice", &streaming()).send();
    let mut answer = within("the answer begins", call).await.unwrap();
    let mut body = Vec::new();
    while !String::from_utf8_lossy(&body).contains("tok1 ") {
        let chunk = within("the first words", answer.chunk()).await.unwrap();
        body.extend_from_slice(&chunk.unwrap());
    }
    let key = site.operator_key.to_str().unwrap();
    let off = [
        "command", "shutdown", "--force", "--node", "node-a", "--key", key,
    ];
    let (order, rest) = tokio::join!(site.ctl(&off), async {
        let mut rest = Vec::new();
        while let Some(chunk) = within("the end", answer.chunk()).await.unwrap() {
            rest.extend_from_slice(&chunk);
        }
        String::from_utf8(rest).unwrap()
    });
    order.unwrap();
    let (_, last) = rest.trim_end().rsplit_once("\n\n").unwrap();
    assert!(last.contains("\"code\":\"answer_cut\""), "{last}");
    assert!(!rest.contains("[DONE]"));

    let calls = site.finished_calls().await;
    assert_eq!(calls[0]["outcome"], "answer_cut", "{calls:?}");
    let printed = site.ctl(&["calls"]).await.unwrap();
    assert!(printed.contains("answer_cut"), "{printed}");
    site.node().until_off().await;
}

#[tokio::test]
async fn a_node_removed_from_the_configuration_is_disconnected() {
    let site = Site::with(SiteOptions {
        nodes: vec![
            ("node-a", NodeOptions::default()),
            ("node-b", NodeOptions::default()),
        ],
        ..SiteOptions::default()
    })
    .await;
    site.wake("node-a").await;
    site.wake("node-b").await;
    let packets = site.wol.packets().len();

    let mut without = site.config.clone();
    without["version"] = json!(2);
    without["nodes"].as_array_mut().unwrap().remove(1);
    let before = site.attempts();
    assert_eq!(site.put_config(&without).await.status, 200);
    // It has lost its connection, and those it opens again.
    eventually("its agent is turned down", || async {
        site.attempts() >= before + 3
    })
    .await;
    assert!(site.node_view("node-b").await.is_none());
    assert!(site.chat().await.is_whole());
    assert!(site.nodes[1].engine().requests().is_empty());

    // Taken back, it is found as it was.
    let mut again = site.config.clone();
    again["version"] = json!(3);
    assert_eq!(site.put_config(&again).await.status, 200);
    site.until_ready("node-b").await;
    assert_eq!(site.nodes[1].boots(), 1);
    assert_eq!(site.wol.packets().len(), packets);
}

/// The operator has asked for hours, and the machine starts again in the
/// middle: what was asked still holds, for that machine alone.
#[tokio::test]
async fn a_keep_awake_survives_a_restart_of_the_node() {
    let site = Site::with(SiteOptions {
        nodes: vec![
            ("node-a", NodeOptions::default()),
            // Nobody asks for this one: when it goes off, so would the other.
            ("node-b", NodeOptions::default()),
        ],
        ..SiteOptions::default()
    })
    .await;
    let (kept, other) = (&site.nodes[0], &site.nodes[1]);
    site.wake("node-a").await;
    site.wake("node-b").await;
    let keep = ["keep-awake", "--node", "node-a", "--until", "3h"];
    site.ctl(&keep).await.unwrap();
    kept.restart().await;
    site.until_ready("node-a").await;
    site.until_heard("node-a").await;

    kept.let_pass(2 * IDLE);
    other.let_pass_until_power_off().await;
    assert_eq!((kept.boots(), kept.power_offs()), (2, 0));
    // It is not for ever.
    kept.let_pass(Duration::from_secs(3 * 3600) - 2 * IDLE);
    kept.let_pass_until_power_off().await;
}

/// The operator may think better of it.
#[tokio::test]
async fn a_keep_awake_is_shortened_or_taken_back() {
    let site = Site::with(SiteOptions {
        nodes: vec![
            ("node-a", NodeOptions::default()),
            ("node-b", NodeOptions::default()),
        ],
        ..SiteOptions::default()
    })
    .await;
    let half_an_hour = Duration::from_secs(1800);
    for (node, change, least) in [
        ("node-a", ["--until", "30m"].as_slice(), half_an_hour),
        ("node-b", ["--cancel"].as_slice(), Duration::ZERO),
    ] {
        site.wake(node).await;
        let ask = async |how: &[&str]| {
            let all = [&["keep-awake", "--node", node][..], how].concat();
            site.ctl(&all).await.unwrap()
        };
        let printed = ask(&["--until", "23h"]).await;
        assert!(printed.contains("will not go off"), "{printed}");
        ask(change).await;
        site.until_heard(node).await;
        let machine = site.nodes.iter().find(|machine| machine.id == node);
        let passed = machine.unwrap().let_pass_until_power_off().await;
        let hours = Duration::from_secs(8 * 3600);
        assert!((least..hours).contains(&passed), "{node}: {passed:?}");
    }
}

/// llama-swap refuses the agent: the node is on, is never ready, and goes off
/// again because nobody can say what it is doing. A call that may wait for hours
/// must not have it switched on and off for all that time.
#[tokio::test]
async fn a_node_that_is_never_ready_is_not_woken_for_ever() {
    // A packet that finds the machine still on is lost: without a second one
    // soon after it, that would be what keeps it off.
    let site = Site::with(SiteOptions {
        wol_interval_s: 1,
        ..SiteOptions::default()
    })
    .await;
    let node = site.node();
    let mut config = site.config.clone();
    config["version"] = json!(2);
    config["clients"][0]["class"] = json!("batch");
    let mut bob = config["clients"][0].clone();
    bob["id"] = json!("bob");
    bob["key_sha256"] = json!(sha256_hex(&client_key("bob")));
    bob["class"] = json!("interactive");
    config["clients"].as_array_mut().unwrap().push(bob);
    config["policy"]["error_retry_s"] = json!(1);
    assert_eq!(site.put_config(&config).await.status, 200);

    site.show_llama_swap_key("node-a", false);
    let waiting = site.call("alice", &streaming()).send();
    let waiting = tokio::spawn(async move { waiting.await.unwrap().text().await.unwrap() });
    for boot in 1..=3 {
        eventually("the node is on", || async {
            node.boots() == boot && node.is_on()
        })
        .await;
        site.until_phase("node-a", "online").await;
        node.let_pass_until_power_off().await;
        eventually("the gateway counts it", || async {
            site.node_view("node-a").await.unwrap()["never_ready"] == boot
        })
        .await;
    }
    // Longer than it takes for a node in error to be tried again.
    tokio::time::sleep(Duration::from_millis(1500)).await;
    assert_eq!((node.boots(), node.power_offs()), (3, 3));
    let view = site.node_view("node-a").await.unwrap();
    assert_eq!(
        (&view["phase"], &view["cause"]),
        (&json!("error"), &json!("never_ready"))
    );
    let printed = site.ctl(&["nodes"]).await.unwrap();
    assert!(printed.contains("never ready 3 times"), "{printed}");
    assert!(printed.contains("deceneo-ctl wake"), "{printed}");
    // Who cannot wait is told at once, the other goes on waiting.
    let refused = Answer::of(site.call("bob", &streaming())).await;
    assert_eq!(refused.status, 503, "{refused:?}");
    assert!(!waiting.is_finished());

    site.show_llama_swap_key("node-a", true);
    site.wake("node-a").await;
    let answer = within("the answer", waiting).await.unwrap();
    assert!(answer.contains("data: [DONE]"), "{answer}");
    let view = site.node_view("node-a").await.unwrap();
    assert_eq!((node.boots(), &view["never_ready"]), (4, &json!(0)));
}
