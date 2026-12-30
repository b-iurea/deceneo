#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The tool as the operator runs it, in front of a control API that answers
//! what the test wants.

use std::collections::BTreeMap;
use std::os::unix::fs::PermissionsExt;
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::Router;
use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use clap::Parser;
use deceneo_proto::{
    Action, Clock, Command, NodeId, Service, SignedCommand, SystemClock, UnixMs, verify,
};
use ed25519_dalek::VerifyingKey;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket};
use tokio::task::JoinHandle;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const WAIT: Duration = Duration::from_secs(10);
/// Instead of a status, for an [`Api`] that never answers that request.
const HANGS: u16 = 0;

/// A directory with a token in it, which goes when the test ends.
struct Dir(PathBuf);

impl Dir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("deceneo-ctl-test-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        let dir = Self(dir);
        std::fs::write(dir.file("token"), format!("{TOKEN}\n")).unwrap();
        mode(&dir.file("token"), 0o640);
        dir
    }

    fn file(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }
}

impl Drop for Dir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

fn mode(path: &Path, mode: u32) {
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(mode)).unwrap();
}

#[derive(Debug)]
struct Ran {
    code: i32,
    out: String,
    err: String,
}

impl Ran {
    fn json(&self) -> Value {
        serde_json::from_str(&self.out).unwrap()
    }
}

async fn ctl(environment: &[(&str, &str)], arguments: &[&str]) -> Ran {
    let output = program(environment, arguments).output();
    let output = tokio::time::timeout(WAIT, output).await.unwrap().unwrap();
    Ran {
        code: output.status.code().unwrap(),
        out: String::from_utf8(output.stdout).unwrap(),
        err: String::from_utf8(output.stderr).unwrap(),
    }
}

fn program(environment: &[(&str, &str)], arguments: &[&str]) -> tokio::process::Command {
    let mut program = tokio::process::Command::new(env!("CARGO_BIN_EXE_deceneo-ctl"));
    program
        .args(arguments)
        .env_clear()
        .envs(environment.iter().copied())
        .stdin(Stdio::null())
        .kill_on_drop(true);
    program
}

type Asked = (String, String, Value);

/// A control API that notes what it is asked.
struct Api {
    url: String,
    asked: Arc<Mutex<Vec<Asked>>>,
    server: JoinHandle<()>,
}

impl Drop for Api {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Api {
    /// `answer` gets the method, the path and the body.
    async fn start(
        answer: impl Fn(&Asked) -> (u16, Value) + Clone + Send + Sync + 'static,
    ) -> Self {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let notes = Arc::clone(&asked);
        let router = Router::new().fallback(move |request: Request| {
            let (answer, notes) = (answer.clone(), Arc::clone(&notes));
            async move {
                let (head, body) = request.into_parts();
                let token = head.headers["authorization"].to_str().unwrap();
                assert_eq!(token, format!("Bearer {TOKEN}"));
                let body = to_bytes(body, 1 << 20).await.unwrap();
                let body = serde_json::from_slice(&body).unwrap_or(Value::Null);
                let asked = (head.method.to_string(), head.uri.to_string(), body);
                let (status, value) = answer(&asked);
                if status == HANGS {
                    return std::future::pending().await;
                }
                notes.lock().unwrap().push(asked);
                let status = StatusCode::from_u16(status).unwrap();
                (status, value.to_string()).into_response()
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self { url, asked, server }
    }

    fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    async fn ctl(&self, dir: &Dir, arguments: &[&str]) -> Ran {
        let token = dir.file("token");
        let environment = [
            ("DECENEO_GATEWAY", self.url.as_str()),
            ("DECENEO_TOKEN_FILE", token.to_str().unwrap()),
        ];
        let ran = ctl(&environment, arguments).await;
        assert!(!format!("{ran:?}").contains(TOKEN), "{ran:?}");
        ran
    }
}

/// An address where nobody answers, as long as the socket is kept. Bound, and
/// never listening: a listener that has been dropped may still answer for a
/// moment, in a program that another test is starting.
fn nobody() -> (TcpSocket, String) {
    let nobody = TcpSocket::new_v4().unwrap();
    nobody.bind("127.0.0.1:0".parse().unwrap()).unwrap();
    let url = format!("http://{}", nobody.local_addr().unwrap());
    (nobody, url)
}

/// Makes a key and gives back what an agent has to know of it.
async fn keygen(dir: &Dir) -> (String, BTreeMap<String, VerifyingKey>) {
    let path = dir.file("anna.key").to_str().unwrap().to_owned();
    let ran = ctl(&[], &["keygen", "--id", "anna-1", "--out", &path]).await;
    assert_eq!(ran.code, 0, "{ran:?}");
    // The lines after the title go into the settings of the agent as they are.
    let (_, settings) = ran.out.split_once("[command_keys]\n").unwrap();
    let keys: BTreeMap<String, String> = toml::from_str(settings).unwrap();
    let keys = keys.into_iter().map(|(name, key)| {
        let bytes: [u8; 32] = STANDARD.decode(key).unwrap().try_into().unwrap();
        (name, VerifyingKey::from_bytes(&bytes).unwrap())
    });
    (path, keys.collect())
}

#[tokio::test]
async fn keygen_keeps_the_private_key_to_its_owner() {
    let dir = Dir::new();
    let (path, keys) = keygen(&dir).await;
    assert_eq!(keys.keys().collect::<Vec<_>>(), ["anna-1"]);
    let permissions = std::fs::metadata(&path).unwrap().permissions();
    assert_eq!(permissions.mode() & 0o777, 0o600);
    let written = std::fs::read_to_string(&path).unwrap();

    // It may be the only copy of a key that is in use.
    let again = ctl(&[], &["keygen", "--id", "b", "--out", &path]).await;
    assert_eq!(again.code, 1, "{again:?}");
    assert!(again.err.contains("cannot create"), "{again:?}");
    assert_eq!(std::fs::read_to_string(&path).unwrap(), written);

    let other = dir.file("other.key").to_str().unwrap().to_owned();
    let ran = ctl(&[], &["--json", "keygen", "--id", "b", "--out", &other]).await;
    let private: BTreeMap<String, String> =
        toml::from_str(&std::fs::read_to_string(&other).unwrap()).unwrap();
    assert!(!ran.out.contains(&private["private_key"]), "{ran:?}");
    assert_eq!(ran.json()["key_id"], "b");
    assert!(ran.json()["public_key"].is_string());
    assert!(!written.contains(&private["private_key"]));

    for id in ["", "a b", "a.b", "a\"", "è"] {
        let ran = ctl(&[], &["keygen", "--id", id, "--out", "/nowhere"]).await;
        assert_eq!(ran.code, 2, "{id}: {ran:?}");
    }
}

#[tokio::test]
async fn hash_key_gives_a_new_key_and_the_hash_the_gateway_wants() {
    let first = ctl(&[], &["--json", "hash-key"]).await.json();
    let second = ctl(&[], &["hash-key", "--json"]).await.json();
    assert_ne!(first["key"], second["key"]);
    for made in [&first, &second] {
        let key = made["key"].as_str().unwrap();
        // 256 bits.
        assert_eq!(key.strip_prefix("deceneo-").unwrap().len(), 64);
        let hash: String = Sha256::digest(key)
            .iter()
            .map(|byte| format!("{byte:02x}"))
            .collect();
        assert_eq!(made["key_sha256"], json!(hash));
    }
    let text = ctl(&[], &["hash-key"]).await.out;
    let line = text.lines().last().unwrap();
    let hash = line.strip_prefix("key_sha256 = \"").unwrap();
    assert_eq!(hash.strip_suffix('"').unwrap().len(), 64);
}

fn delivery(asked: &[Asked]) -> SignedCommand {
    let (method, path, body) = &asked[0];
    assert_eq!(
        (method.as_str(), path.as_str()),
        ("POST", "/control/v1/commands")
    );
    assert_eq!(body["node"], "node-a");
    serde_json::from_value(body["command"].clone()).unwrap()
}

fn opened(command: &Value) -> Command {
    let payload = STANDARD.decode(command["payload"].as_str().unwrap());
    serde_json::from_slice(&payload.unwrap()).unwrap()
}

/// Accepts a command and then tells its states, one for each question.
async fn agent(states: &'static [&'static str]) -> Api {
    let questions = Arc::new(AtomicUsize::new(0));
    let sent = Arc::new(Mutex::new(String::new()));
    Api::start(move |(method, _, body)| {
        if method == "POST" {
            let id = opened(&body["command"]).command_id;
            sent.lock().unwrap().clone_from(&id);
            return (202, json!({"command_id": id}));
        }
        let question = questions.fetch_add(1, Ordering::Relaxed);
        let state = states[question.min(states.len() - 1)];
        let other = json!({"command_id": "another", "status": "succeeded"});
        let mine = json!({"command_id": *sent.lock().unwrap(), "status": state,
                          "message": format!("it was {state}")});
        (200, json!({"commands": [other, mine]}))
    })
    .await
}

#[tokio::test]
async fn commands_are_signed_here_for_one_node() {
    let dir = Dir::new();
    let (key, keys) = keygen(&dir).await;
    let reason = "maintenance".to_owned();
    for (arguments, action) in [
        (
            &["shutdown", "--force", "--reason", "maintenance"][..],
            Action::Shutdown {
                reason: reason.clone(),
                force: true,
            },
        ),
        (
            &["shutdown", "--reason", "maintenance"],
            Action::Shutdown {
                reason,
                force: false,
            },
        ),
        (
            &["restart-service"],
            Action::RestartService {
                service: Service::LlamaSwap,
            },
        ),
        (&["diagnostics"], Action::CollectDiagnostics),
    ] {
        let api = agent(&["delivered", "running", "succeeded"]).await;
        let before = SystemClock.now();
        let arguments = [
            &["command"][..],
            arguments,
            &["--node", "node-a", "--key", &key],
        ];
        let ran = api.ctl(&dir, &arguments.concat()).await;
        assert_eq!(ran.code, 0, "{ran:?}");
        assert!(ran.out.contains("Done. it was succeeded"), "{ran:?}");

        let envelope = delivery(&api.asked());
        let node = NodeId::new("node-a").unwrap();
        let command = verify(&envelope, &keys, &node, SystemClock.now()).unwrap();
        assert_eq!(command.action, action);
        assert!(command.issued_at >= before && command.issued_at <= SystemClock.now());
        let valid = command.expires_at.0 - command.issued_at.0;
        assert_eq!(valid, 60_000);
        let other = NodeId::new("node-b").unwrap();
        assert!(verify(&envelope, &keys, &other, SystemClock.now()).is_err());
        let late = UnixMs(command.expires_at.0 + 1);
        assert!(verify(&envelope, &keys, &node, late).is_err());
        let private = std::fs::read_to_string(&key).unwrap();
        let private = private.lines().nth(1).unwrap().split('"').nth(1).unwrap();
        assert!(!format!("{:?}{ran:?}", api.asked()).contains(private));
    }
}

/// A script has to tell them apart, and a person too.
#[tokio::test]
async fn every_way_not_to_succeed_has_its_code_and_its_words() {
    let dir = Dir::new();
    let (key, _) = keygen(&dir).await;
    let command = [
        "command",
        "diagnostics",
        "--node",
        "node-a",
        "--key",
        &key,
        "--wait",
        "1s",
    ];
    for (states, code, words) in [
        (&["accepted", "rejected"][..], 3, "error: rejected: "),
        (&["running", "failed"], 4, "error: failed: "),
        (
            &["running"],
            5,
            "error: no outcome yet: the last known state is \"running\"",
        ),
    ] {
        let (api, other) = tokio::join!(agent(states), agent(states));
        let for_programs = [&["--json"][..], &command].concat();
        let (ran, json) = tokio::join!(api.ctl(&dir, &command), other.ctl(&dir, &for_programs));
        assert_eq!(ran.code, code, "{ran:?}");
        assert!(ran.err.starts_with(words), "{ran:?}");
        assert!(!ran.out.contains("Done"), "{ran:?}");
        if code != 5 {
            let last = states.last().unwrap();
            assert!(ran.err.contains(&format!("it was {last}")), "{ran:?}");
        }
        assert_eq!(json.code, code, "{json:?}");
        assert_eq!(json.json()["status"], *states.last().unwrap());
    }

    // The gateway says no: nothing was sent, nothing is waited for.
    let api = Api::start(|_| {
        let error = json!({"code": "not_connected", "message": "Not done:\u{1b} it is off."});
        (409, json!({"error": error}))
    })
    .await;
    let ran = api.ctl(&dir, &command).await;
    assert_eq!(ran.code, 1, "{ran:?}");
    assert!(ran.err.contains("Not done:\u{fffd} it is off."), "{ran:?}");
    assert_eq!(api.asked().len(), 1);
}

/// A gateway that reads one request, writes `answer` and hangs up, or that does
/// nothing at all after reading. Gives the id of the command it was sent.
async fn broken(answer: Option<&'static str>) -> (String, JoinHandle<String>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    let task = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut read = Vec::new();
        let body = loop {
            assert_ne!(stream.read_buf(&mut read).await.unwrap(), 0);
            let text = String::from_utf8_lossy(&read);
            let body = text.split_once("\r\n\r\n").map(|(_, body)| body);
            if let Some(Ok(body)) = body.map(serde_json::from_str::<Value>) {
                break body;
            }
        };
        match answer {
            Some(answer) => stream.write_all(answer.as_bytes()).await.unwrap(),
            // Until the other one gives up.
            None => {
                let _ = stream.read(&mut [0]).await;
            }
        }
        opened(&body["command"]).command_id
    });
    (url, task)
}

/// From when the command may have left, nobody can say that it has not run.
#[tokio::test]
async fn a_command_whose_answer_is_lost_may_still_run() {
    let dir = Dir::new();
    let (key, _) = keygen(&dir).await;
    let token = dir.file("token").to_str().unwrap().to_owned();
    for (case, answer) in [
        ("not a word", Some("")),
        (
            "half an answer",
            Some("HTTP/1.1 202 Accepted\r\ncontent-length: 100\r\n\r\n{"),
        ),
        ("silence", None),
    ] {
        for json in [false, true] {
            if json && answer.is_none() {
                // A second of silence is enough.
                continue;
            }
            let (url, gateway) = broken(answer).await;
            let mut arguments = vec!["command", "diagnostics", "--node", "node-a"];
            arguments.extend(["--key", &key, "--token-file", &token, "--gateway", &url]);
            arguments.extend(["--wait", "1s"]);
            arguments.extend(json.then_some("--json"));
            let started = Instant::now();
            let ran = ctl(&[], &arguments).await;
            assert!(started.elapsed() < Duration::from_secs(5), "{case}");
            let id = gateway.await.unwrap();
            assert_eq!(ran.code, 5, "{case}: {ran:?}");
            assert!(ran.err.contains("is not known"), "{case}: {ran:?}");
            assert!(ran.err.contains(&id), "{case}: {ran:?}");
            assert!(
                ran.err.contains("node-a may still begin it"),
                "{case}: {ran:?}"
            );
            assert!(!ran.out.contains("Sent"), "{case}: {ran:?}");
            if json {
                assert_eq!(ran.json()["command_id"], *id, "{case}");
                assert_eq!(ran.json()["status"], "unknown", "{case}");
            }
        }
    }

    // It has not left, or it has been refused, whatever the refusal is like.
    let (nobody, url) = nobody();
    let refusal = "HTTP/1.1 503 Service Unavailable\r\ncontent-length: 9\r\n\r\nno";
    let (refusing, gateway) = broken(Some(refusal)).await;
    for (url, reason) in [(&url, "cannot be reached"), (&refusing, "503")] {
        let mut arguments = vec!["command", "diagnostics", "--node", "node-a"];
        arguments.extend(["--key", &key, "--token-file", &token, "--gateway", url]);
        let ran = ctl(&[], &arguments).await;
        assert_eq!(ran.code, 1, "{ran:?}");
        assert!(ran.err.contains(reason), "{ran:?}");
        assert!(!ran.err.contains("may still"), "{ran:?}");
    }
    gateway.await.unwrap();
    drop(nobody);
}

/// A device that is always full.
fn full() -> Stdio {
    let device = std::fs::OpenOptions::new().write(true).open("/dev/full");
    Stdio::from(device.unwrap())
}

/// Runs the tool with its output on a full disk: its exit code and its errors.
async fn on_a_full_disk(arguments: &[&str], errors: Stdio) -> (Option<i32>, String) {
    let mut program = program(&[], arguments);
    // Not `output()`, which would read the output itself.
    let child = program.stdout(full()).stderr(errors).spawn().unwrap();
    let output = tokio::time::timeout(WAIT, child.wait_with_output()).await;
    let output = output.unwrap().unwrap();
    let errors = String::from_utf8(output.stderr).unwrap();
    (output.status.code(), errors)
}

/// The output of a script goes to a file, and the disk can be full. Whoever took
/// that for "not sent" would send the command twice.
#[tokio::test]
async fn a_command_that_was_sent_is_never_taken_for_one_that_was_not() {
    let dir = Dir::new();
    let (key, _) = keygen(&dir).await;
    let token = dir.file("token").to_str().unwrap().to_owned();
    let order = ["command", "shutdown", "--node", "node-a", "--wait", "1s"];
    let order = [&order[..], &["--key", &key, "--token-file", &token]].concat();
    for (states, json, last) in [
        (&["succeeded"][..], false, "unknown"),
        (&["succeeded"], true, "succeeded"),
        (&["rejected"], true, "rejected"),
        (&["running"], true, "running"),
    ] {
        let api = agent(states).await;
        let mut arguments = [&order[..], &["--gateway", &api.url]].concat();
        arguments.extend(json.then_some("--json"));
        let (code, err) = on_a_full_disk(&arguments, Stdio::piped()).await;
        assert_eq!(code, Some(5), "{states:?}: {err}");
        let command = opened(&api.asked()[0].2["command"]);
        let until = time::OffsetDateTime::from_unix_timestamp(command.expires_at.0 / 1000);
        let until = until.unwrap();
        let until = until.format(&time::format_description::well_known::Rfc3339);
        let state = format!("\"{last}\"");
        for part in [&command.command_id, &state, "node-a", "No space left"] {
            assert!(err.contains(part), "{states:?}: {part}: {err}");
        }
        // What is over is not said to be under way.
        let over = ["succeeded", "rejected"].contains(&last);
        for part in [&until.unwrap(), "no outcome yet"] {
            assert_eq!(err.contains(part), !over, "{states:?}: {part}: {err}");
        }

        // Not even the error can be written.
        let (code, _) = on_a_full_disk(&arguments, full()).await;
        assert_eq!(code, Some(5), "{states:?}");
    }

    // The answer was lost as well.
    let (url, gateway) = broken(Some("")).await;
    let arguments = [&order[..], &["--gateway", &url, "--json"]].concat();
    let (code, err) = on_a_full_disk(&arguments, Stdio::piped()).await;
    assert_eq!(code, Some(5), "{err}");
    assert!(err.contains(&gateway.await.unwrap()), "{err}");
    assert!(err.contains("node-a may still begin it"), "{err}");

    // The disk fills up, or the reader leaves, after the first line.
    struct OneLine;
    impl std::io::Write for OneLine {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            if bytes.starts_with(b"Done") {
                return Err(std::io::ErrorKind::BrokenPipe.into());
            }
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let api = agent(&["succeeded"]).await;
    let arguments = [&["deceneo-ctl"][..], &order, &["--gateway", &api.url]].concat();
    let arguments = deceneo_ctl::cli::Arguments::parse_from(arguments);
    let failure = deceneo_ctl::run(arguments, &mut OneLine).await.unwrap_err();
    assert_eq!(failure.exit_code(), 5, "{failure}");
    assert!(failure.to_string().contains("\"succeeded\""), "{failure}");
}

/// `--wait` is all the time there is, whatever the gateway does; and a length
/// that makes no sense is said before the command leaves.
#[tokio::test]
async fn the_wait_is_never_longer_than_asked() {
    let dir = Dir::new();
    let (key, _) = keygen(&dir).await;
    let api = Api::start(|(method, ..)| match method.as_str() {
        "POST" => (202, json!({})),
        _ => (HANGS, Value::Null),
    })
    .await;
    let command = |wait| {
        let order = ["command", "diagnostics", "--node", "node-a", "--key", &key];
        [&order[..], &["--wait", wait]].concat()
    };
    for wait in ["9999999999999999999s", "11m", "601s", "0s"] {
        let ran = api.ctl(&dir, &command(wait)).await;
        assert_eq!(ran.code, 2, "{wait}: {ran:?}");
    }
    assert!(api.asked().is_empty(), "sent all the same");

    let started = Instant::now();
    let ran = api.ctl(&dir, &command("1s")).await;
    assert!(started.elapsed() < Duration::from_secs(5), "{ran:?}");
    assert_eq!(ran.code, 5, "{ran:?}");
    assert!(ran.err.contains("may still begin it"), "{ran:?}");
    assert_eq!(api.asked().len(), 1);

    // The other length the tool takes.
    let keep = ["keep-awake", "--node", "node-a", "--until"];
    for until in ["9999999999999999999s", "106751991167300d"] {
        let ran = api.ctl(&dir, &[&keep[..], &[until]].concat()).await;
        assert_eq!(ran.code, 1, "{until}: {ran:?}");
        assert!(ran.err.contains("too far away"), "{until}: {ran:?}");
    }
    assert_eq!(api.asked().len(), 1);
}

#[tokio::test]
async fn a_key_that_others_can_read_signs_nothing() {
    let dir = Dir::new();
    let (key, _) = keygen(&dir).await;
    let api = agent(&["succeeded"]).await;
    let command = ["command", "diagnostics", "--node", "node-a", "--key", &key];
    for open in [0o640, 0o604, 0o620, 0o601] {
        mode(Path::new(&key), open);
        let ran = api.ctl(&dir, &command).await;
        assert_eq!(ran.code, 1, "{open:o}: {ran:?}");
        assert!(ran.err.contains("chmod go="), "{ran:?}");
    }
    assert!(api.asked().is_empty());

    // Not a word of a file that is not what it should be.
    mode(Path::new(&key), 0o600);
    std::fs::write(&key, "key_id = \"a\"\nprivate_key = \"half-of-a-secret").unwrap();
    let ran = api.ctl(&dir, &command).await;
    assert!(ran.err.contains("is not a key made by keygen"), "{ran:?}");
    assert!(!ran.err.contains("half-of-a-secret"), "{ran:?}");
}

#[tokio::test]
async fn lists_are_tables_or_json() {
    let dir = Dir::new();
    let nodes = json!({"waiting_calls": 1, "running_calls": 0, "nodes": [
        {"id": "node-a", "phase": "online", "ready": true, "loaded": null, "maintenance": false},
    ]});
    let served = nodes.clone();
    let api = Api::start(move |(_, path, _)| match path.as_str() {
        "/control/v1/nodes" => (200, served.clone()),
        _ => (200, json!({"calls": []})),
    })
    .await;
    let ran = api.ctl(&dir, &["nodes"]).await;
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(ran.out.contains("node-a  online  yes    -"), "{}", ran.out);
    assert!(
        ran.out.contains("1 calls waiting, 0 running"),
        "{}",
        ran.out
    );
    assert_eq!(api.ctl(&dir, &["nodes", "--json"]).await.json(), nodes);
    let ran = api.ctl(&dir, &["calls", "--limit", "7"]).await;
    assert!(ran.out.starts_with("RECEIVED"), "{ran:?}");
    let paths: Vec<String> = api.asked().into_iter().map(|(_, path, _)| path).collect();
    assert_eq!(paths.last().unwrap(), "/control/v1/calls?limit=7");
}

#[tokio::test]
async fn a_node_is_woken_and_kept_awake() {
    let dir = Dir::new();
    let api = Api::start(|_| (202, json!({"node": "node-a"}))).await;
    let ran = api.ctl(&dir, &["wake", "--node", "node-a"]).await;
    assert_eq!(ran.code, 0, "{ran:?}");
    let keep = [
        "keep-awake",
        "--node",
        "node-a",
        "--reason",
        "backup",
        "--until",
    ];
    let before = SystemClock.now();
    let ran = api.ctl(&dir, &[&keep[..], &["2h"]].concat()).await;
    assert_eq!(ran.code, 0, "{ran:?}");
    let at = "2027-01-15T09:00:00+01:00";
    let ran = api.ctl(&dir, &[&keep[..], &[at]].concat()).await;
    assert!(ran.out.contains("before 2027-01-15T08:00:00Z"), "{ran:?}");

    let asked = api.asked();
    let wake = json!({"reason": "asked by the operator"});
    let path = "/control/v1/nodes/node-a/wake".to_owned();
    assert_eq!(asked[0], ("POST".to_owned(), path, wake));
    assert_eq!(asked[1].1, "/control/v1/nodes/node-a/keep-awake");
    assert_eq!(asked[1].2["reason"], "backup");
    let until = asked[1].2["until"].as_i64().unwrap() - before.0;
    assert!((7_200_000..7_210_000).contains(&until), "{until}");
    assert_eq!(asked[2].2["until"], 1_800_000_000_000_i64);

    // One of the two, and a reason only for what has one.
    for wrong in [
        &[&keep[..], &["2"]].concat()[..],
        &[&keep[..], &["2h", "--cancel"]].concat(),
        &keep[..3],
        &keep[..5],
        &[
            "keep-awake",
            "--node",
            "node-a",
            "--cancel",
            "--reason",
            "x",
        ],
    ] {
        let ran = api.ctl(&dir, wrong).await;
        assert_eq!(ran.code, 2, "{wrong:?}: {ran:?}");
    }
    let ran = api.ctl(&dir, &["wake", "--node", "../nodes"]).await;
    assert_eq!(ran.code, 2, "{ran:?}");
    assert_eq!(api.asked().len(), 3);
}

/// The answer says how the node is, and the operator is told if it was late.
#[tokio::test]
async fn a_node_that_is_going_off_is_said_to_be() {
    let dir = Dir::new();
    let api = Api::start(|_| (202, json!({"node": "node-a", "phase": "shutting_down"}))).await;
    let at = "2027-01-15T09:00:00+01:00";
    let keep = ["keep-awake", "--node", "node-a", "--until", at];
    let ran = api.ctl(&dir, &keep).await;
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(ran.out.contains("node-a is going off"), "{ran:?}");
    let holds = "holds when it is on again, until 2027-01-15T08:00:00Z";
    assert!(ran.out.contains(holds), "{ran:?}");

    let cancel = ["keep-awake", "--node", "node-a", "--cancel"];
    let ran = api.ctl(&dir, &cancel).await;
    assert_eq!(ran.code, 0, "{ran:?}");
    assert!(ran.out.contains("when it is idle"), "{ran:?}");
    let (method, path, _) = api.asked().pop().unwrap();
    let expected = "/control/v1/nodes/node-a/keep-awake";
    assert_eq!((method.as_str(), path.as_str()), ("DELETE", expected));
}

#[tokio::test]
async fn the_token_comes_from_a_file_that_not_everybody_can_read() {
    let dir = Dir::new();
    let api = Api::start(|_| (200, json!({"nodes": []}))).await;
    let ran = ctl(&[("DECENEO_GATEWAY", &api.url)], &["nodes"]).await;
    assert_eq!(ran.code, 1);
    assert!(ran.err.contains("--token-file"), "{ran:?}");
    let ran = ctl(&[], &["nodes", "--token", TOKEN]).await;
    assert_eq!(
        ran.code, 2,
        "a token on the command line is seen by everybody"
    );
    mode(&dir.file("token"), 0o644);
    let ran = api.ctl(&dir, &["nodes"]).await;
    assert_eq!(ran.code, 1);
    assert!(ran.err.contains("others can use it"), "{ran:?}");
    mode(&dir.file("token"), 0o600);
    // Not a loopback address, and yet it leads here and nowhere else: without
    // the check the API would be asked, and no packet would leave the machine.
    let elsewhere = api.url.replace("127.0.0.1", "0.0.0.0");
    let ran = api.ctl(&dir, &["nodes", "--gateway", &elsewhere]).await;
    assert_eq!(ran.code, 1);
    assert!(ran.err.contains("ssh -L"), "{ran:?}");
    assert!(api.asked().is_empty());

    drop(api);
    let (_nobody, url) = nobody();
    let file = dir.file("token");
    let arguments = [
        "nodes",
        "--gateway",
        &url,
        "--token-file",
        file.to_str().unwrap(),
    ];
    let ran = ctl(&[], &arguments).await;
    assert_eq!(ran.code, 1);
    assert!(ran.err.contains("cannot be reached"), "{ran:?}");
}
