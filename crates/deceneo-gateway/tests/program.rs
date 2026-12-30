#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The program itself: its options, its logs, how it stops.

mod support;

use std::process::{Output, Stdio};

use deceneo_sim::WolListener;
use serde_json::{Value, json};
use support::machine::{Machine, NODE_KEY, TOKEN};
use support::{Answer, CHAT, WAIT, config, sha256_hex, within};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, BufReader};
use tokio::process::Command;

fn program(machine: &Machine) -> Command {
    let mut command = Command::new(env!("CARGO_BIN_EXE_deceneo-gateway"));
    command
        .arg("--config")
        .arg(machine.file("gateway.toml"))
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .kill_on_drop(true);
    command
}

/// Every line must be a JSON object: they are read by a program.
fn check_log(text: &str) {
    for line in text.lines() {
        let line: Value = serde_json::from_str(line).expect(line);
        assert!(line["level"].is_string(), "{line}");
    }
}

#[tokio::test]
async fn starts_works_and_stops_on_sigterm_without_telling_secrets() {
    // Nobody is there: the call waits for a node that never comes.
    let machine = Machine::new(&config(&[("node-a", "http://127.0.0.1:1".to_owned())]));
    let mac = "aa:bb:cc:dd:ee:00".parse().unwrap();
    let wol = WolListener::start().await;
    machine.write_settings(&format!(
        "commit_stream_after_ms = 20\n[wake]\ntargets = [\"{}\"]",
        wol.addr()
    ));
    let mut gateway = program(&machine).spawn().unwrap();
    let mut stderr = BufReader::new(gateway.stderr.take().unwrap());
    let mut log = String::new();
    let started: Value = loop {
        let mut line = String::new();
        let read = within(stderr.read_line(&mut line)).await.unwrap();
        assert!(read > 0, "it has ended: {log}");
        log.push_str(&line);
        let line: Value = serde_json::from_str(&line).unwrap();
        if line["fields"]["message"] == "gateway started" {
            break line["fields"].clone();
        }
    };
    assert_eq!(started["version"], env!("CARGO_PKG_VERSION"));
    let port = |name: &str| started[name].as_str().unwrap().to_owned();

    let http = machine.http();
    let healthy = Answer::of(http.get(format!("http://{}/healthz", port("control")))).await;
    assert_eq!(healthy.status, 200);
    let text = "nobody else may read this";
    let body = json!({
        "model": "smart", "stream": true,
        "messages": [{"role": "user", "content": text}],
    });
    let call = http
        .post(format!("https://{}{CHAT}", port("clients")))
        .bearer_auth("key-alice")
        .body(body.to_string());
    let mut waiting = within(call.send()).await.unwrap();
    assert_eq!(waiting.status(), 200);
    assert!(wol.wait_for(mac, WAIT).await);

    let pid = gateway.id().unwrap().to_string();
    let killed = Command::new("kill").args(["-TERM", &pid]).status();
    assert!(killed.await.unwrap().success());
    support::read_until(&mut waiting, "gateway_stopping").await;
    let status = within(gateway.wait()).await.unwrap();
    assert!(status.success(), "{status}");
    within(stderr.read_to_string(&mut log)).await.unwrap();
    let mut printed = String::new();
    let mut stdout = gateway.stdout.take().unwrap();
    within(stdout.read_to_string(&mut printed)).await.unwrap();
    assert_eq!(printed, "");

    check_log(&log);
    assert!(log.contains("gateway stopped"), "{log}");
    let hash = sha256_hex("key-alice");
    for secret in [TOKEN, NODE_KEY, "key-alice", &hash, text] {
        assert!(!log.contains(secret), "{log}");
    }
}

#[tokio::test]
async fn settings_it_cannot_use_end_it_with_an_error() {
    let machine = Machine::new(&config(&[]));
    machine.write_settings("[limit]\n");
    let output = within(program(&machine).output()).await.unwrap();
    assert_eq!(output.status.code(), Some(1));
    let log = String::from_utf8(output.stderr).unwrap();
    check_log(&log);
    assert!(log.contains("unknown field `limit`"), "{log}");
}

#[tokio::test]
async fn it_says_what_it_is() {
    let ask = async |option: &str| -> Output {
        let output = Command::new(env!("CARGO_BIN_EXE_deceneo-gateway"))
            .arg(option)
            .output();
        tokio::time::timeout(WAIT, output).await.unwrap().unwrap()
    };
    let help = String::from_utf8(ask("--help").await.stdout).unwrap();
    assert!(help.contains("/etc/deceneo/gateway.toml"), "{help}");
    let version = String::from_utf8(ask("--version").await.stdout).unwrap();
    assert!(version.contains(env!("CARGO_PKG_VERSION")), "{version}");
}
