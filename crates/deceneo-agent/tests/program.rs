#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The program itself: its options, its logs, how it stops.

mod support;

use std::process::{Output, Stdio};
use std::time::Duration;

use deceneo_sim::{FakeLlamaSwap, FakeOptions};
use support::*;
use tokio::net::UnixDatagram;
use tokio::process::Command;

const KEY: &str = "the-key-of-llama-swap";

/// The settings file of a node, with the API key `key` in a file of its own.
fn config(node: &FakeNode, sim: &FakeLlamaSwap, gateway: &FakeGateway, key: &str) {
    let text = settings_text(node, &sim.url())
        .replace("ws://127.0.0.1:1", &gateway.url())
        .replace(
            "lan_interface",
            &format!(
                "llama_swap_api_key_file = \"{}/key\"\nlan_interface",
                node.dir().display()
            ),
        );
    node.write("agent.toml", &text);
    node.write("key", key);
}

fn agent(node: &FakeNode) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_deceneo-agent"));
    command
        .arg("--config")
        .arg(node.dir().join("agent.toml"))
        .env_remove("NOTIFY_SOCKET")
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Every line must be a JSON object: they are read by a program.
fn log(output: &Output) -> String {
    assert!(output.stdout.is_empty());
    let text = String::from_utf8(output.stderr.clone()).unwrap();
    for line in text.lines() {
        let line: serde_json::Value = serde_json::from_str(line).expect(line);
        assert!(line["level"].is_string(), "{line}");
    }
    text
}

async fn secured_llama_swap() -> FakeLlamaSwap {
    FakeLlamaSwap::start(FakeOptions {
        models: vec![MODEL.to_owned()],
        api_key: Some(KEY.to_owned()),
        ..FakeOptions::default()
    })
    .await
}

#[tokio::test]
async fn starts_works_and_stops_on_sigterm_without_telling_secrets() {
    let node = FakeNode::new();
    let sim = secured_llama_swap().await;
    let gateway = FakeGateway::start().await;
    for (key, ready) in [(KEY, true), ("a-wrong-key", false)] {
        config(&node, &sim, &gateway, key);
        let socket = node.dir().join("notify");
        let _ = std::fs::remove_file(&socket);
        let systemd = UnixDatagram::bind(&socket).unwrap();
        let program = agent(&node)
            .env("NOTIFY_SOCKET", &socket)
            .env("WATCHDOG_USEC", "20000")
            .spawn()
            .unwrap();
        let mut buffer = [0; 64];
        for expected in ["READY=1", "WATCHDOG=1", "WATCHDOG=1"] {
            let length = within("a sign of life", systemd.recv(&mut buffer))
                .await
                .unwrap();
            assert_eq!(&buffer[..length], expected.as_bytes());
        }
        let mut link = gateway.agent().await;
        if ready {
            link.ready().await;
        }

        let pid = program.id().unwrap().to_string();
        let killed = Command::new("kill").args(["-TERM", &pid]).status();
        assert!(killed.await.unwrap().success());
        while link.next_or_end().await.is_some() {}
        let output = within("the program to end", program.wait_with_output())
            .await
            .unwrap();
        assert!(output.status.success(), "{:?}", output.status);
        let log = log(&output);
        assert!(log.contains("agent started"), "{log}");
        assert!(log.contains("agent stopped"), "{log}");
        assert_eq!(log.contains("refused with status 401"), !ready, "{log}");
        assert!(!log.contains(key), "{log}");
    }
}

#[tokio::test]
async fn settings_it_cannot_use_end_it_with_an_error() {
    let node = FakeNode::new();
    node.write("agent.toml", "node_id = \"node-b\"\n");
    let output = within("the program to end", agent(&node).output())
        .await
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let log = log(&output);
    assert!(log.contains("cannot parse the settings"), "{log}");

    let output = Command::new(env!("CARGO_BIN_EXE_deceneo-agent"))
        .arg("--help")
        .output();
    let output = within("the help", output).await.unwrap();
    let help = String::from_utf8(output.stdout).unwrap();
    assert!(help.contains("/etc/deceneo/agent.toml"), "{help}");
}

#[tokio::test]
async fn a_llama_swap_that_cannot_be_resumed_is_not_ready_and_the_log_says_why() {
    let node = FakeNode::new();
    let gateway = FakeGateway::start().await;
    let llama_swap = ScriptedLlamaSwap::start(Script {
        resume: Reply::Http(404, ""),
        ..Script::default()
    })
    .await;
    let text = settings_text(&node, &llama_swap.url);
    node.write(
        "agent.toml",
        &text.replace("ws://127.0.0.1:1", &gateway.url()),
    );
    let program = agent(&node).spawn().unwrap();
    let mut link = gateway.agent().await;
    // Long enough for several attempts.
    let _ = tokio::time::timeout(Duration::from_millis(200), link.ready())
        .await
        .expect_err("ready although it may be paused");

    let pid = program.id().unwrap().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status();
    assert!(killed.await.unwrap().success());
    drop(link);
    let output = within("the program to end", program.wait_with_output())
        .await
        .unwrap();
    let log = log(&output);
    let said = log.matches("llama-swap refuses to be resumed").count();
    assert_eq!(said, 1, "{log}");
}
