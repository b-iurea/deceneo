#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The control API over HTTP, in front of a real scheduler and a real
//! database.

mod support;

use std::sync::Arc;
use std::time::Duration;

use deceneo_gateway::control::{ControlContext, ControlOptions, ControlToken, control_router};
use deceneo_gateway::routing::NodePhase;
use deceneo_gateway::secret::Secret;
use deceneo_gateway::store::{Store, StoreOptions};
use deceneo_proto::{GatewayMessage, ManualClock, Telemetry, TrafficClass, UnixMs};
use rusqlite::Connection;
use serde_json::{Value, json};
use support::*;
use tokio::net::TcpListener;
use tokio::task::JoinHandle;
use tokio::time::sleep;

const TOKEN: &str = "0123456789abcdef0123456789abcdef";
const NOW: i64 = 1_800_000_000_000;
const DAY: i64 = 24 * 3600 * 1000;
/// Nobody answers there: these tests never send a call.
const NOWHERE: &str = "http://127.0.0.1:1";

struct Control {
    url: String,
    http: reqwest::Client,
    server: JoinHandle<()>,
}

impl Drop for Control {
    fn drop(&mut self) {
        self.server.abort();
    }
}

impl Control {
    async fn new(gateway: &Gateway) -> Self {
        Self::with(gateway, gateway.store.clone(), WAIT).await
    }

    async fn with(gateway: &Gateway, store: Store, database_timeout: Duration) -> Self {
        let router = control_router(ControlContext {
            scheduler: gateway.scheduler.clone(),
            store,
            token: ControlToken::new(&Secret::new(TOKEN)).unwrap(),
            node_keys: node_keys(&[]),
            clock: Arc::new(ManualClock::new(UnixMs(NOW))),
            options: ControlOptions {
                body_timeout: Duration::from_millis(200),
                database_timeout,
            },
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let server = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            url,
            http: http_client(),
            server,
        }
    }

    fn request(&self, method: &str, path: &str) -> reqwest::RequestBuilder {
        let method = method.parse().unwrap();
        self.http
            .request(method, format!("{}{path}", self.url))
            .bearer_auth(TOKEN)
    }

    async fn get(&self, path: &str) -> Answer {
        Answer::of(self.request("GET", path)).await
    }

    async fn send(&self, method: &str, path: &str, body: impl ToString) -> Answer {
        Answer::of(self.request(method, path).body(body.to_string())).await
    }

    async fn put(&self, config: &Value) -> Answer {
        self.send("PUT", "/control/v1/config", config).await
    }
}

fn one_node() -> Value {
    config(&[("node-a", NOWHERE.to_owned())])
}

fn version(number: u64) -> Value {
    let mut config = one_node();
    config["version"] = json!(number);
    config
}

/// The status, and the `code` of the error.
fn problem(answer: &Answer) -> (u16, String) {
    let error = &answer.json()["error"];
    assert!(error["message"].is_string(), "{}", answer.body);
    (answer.status, error["code"].as_str().unwrap().to_owned())
}

#[tokio::test]
async fn nothing_but_healthz_is_open_without_the_token() {
    let gateway = Setup::new(one_node()).start().await;
    let control = Control::new(&gateway).await;
    let paths = [
        ("GET", "/control/v1/nodes"),
        ("GET", "/control/v1/calls"),
        ("GET", "/control/v1/sessions"),
        ("GET", "/control/v1/commands"),
        ("GET", "/control/v1/telemetry"),
        ("POST", "/control/v1/commands"),
        ("POST", "/control/v1/nodes/node-a/wake"),
        ("POST", "/control/v1/nodes/node-a/keep-awake"),
        ("PUT", "/control/v1/config"),
        // Not even what does not exist is told.
        ("GET", "/control/v1/config"),
        ("GET", "/control/v1/nothing"),
        ("GET", "/healthz/more"),
        ("GET", "/"),
        ("DELETE", "/control/v1/nodes"),
    ];
    let almost = &TOKEN[..31];
    let longer = format!("{TOKEN}0");
    for (method, path) in paths {
        let request = || {
            let method = method.parse().unwrap();
            let url = format!("{}{path}", control.url);
            control.http.request(method, url).body("{}")
        };
        for (case, request) in [
            ("nothing", request()),
            ("part of it", request().bearer_auth(almost)),
            ("more than it", request().bearer_auth(&longer)),
            (
                "nothing in it",
                request().header("authorization", "Bearer "),
            ),
            ("a client's header", request().header("x-api-key", TOKEN)),
            ("a client's key", request().bearer_auth("key-alice")),
            ("another scheme", request().basic_auth("a", Some(TOKEN))),
        ] {
            let answer = Answer::of(request).await;
            let expected = (401, "invalid_token".to_owned());
            assert_eq!(problem(&answer), expected, "{method} {path}: {case}");
            assert_eq!(answer.headers["www-authenticate"], "Bearer");
        }
    }
    let open = Answer::of(control.http.get(format!("{}/healthz", control.url))).await;
    assert_eq!(open.status, 200);

    for (method, path, expected) in [
        ("GET", "/control/v1/nothing", (404, "unknown_path")),
        ("GET", "/v1/models", (404, "unknown_path")),
        ("GET", "/agent/v1", (404, "unknown_path")),
        ("DELETE", "/control/v1/nodes", (405, "method_not_allowed")),
    ] {
        let answer = control.send(method, path, "").await;
        let (status, code) = problem(&answer);
        assert_eq!((status, code.as_str()), expected, "{method} {path}");
    }
}

#[test]
fn a_token_that_can_be_guessed_is_refused() {
    for weak in [
        "",
        &TOKEN[1..],
        "0123456789abcdef 0123456789abcdef",
        "è".repeat(20).as_str(),
    ] {
        assert!(ControlToken::new(&Secret::new(weak)).is_err(), "{weak:?}");
    }
}

#[tokio::test]
async fn healthz_tells_when_the_database_cannot_be_written() {
    let gateway = Setup::new(one_node()).start().await;
    let control = Control::new(&gateway).await;
    let healthy = control.get("/healthz").await;
    assert_eq!(healthy.status, 200);
    assert_eq!(
        healthy.json(),
        json!({
            "status": "ok",
            "scheduler_running": true,
            "database": {
                "writable": true, "waiting_writes": 0, "oldest_waiting_ms": null,
                "failed_writes": 0, "dropped_telemetry": 0,
            },
        })
    );

    let (store, other) = locked_store(&gateway);
    let control = Control::with(&gateway, store.clone(), Duration::from_millis(50)).await;
    store.open_session(&node_id("node-a"), UnixMs(1), "test");
    eventually("the trouble shows", || async {
        control.get("/healthz").await.status == 503
    })
    .await;
    let failing = control.get("/healthz").await.json();
    assert_eq!(failing["status"], "failing");
    assert_eq!(failing["scheduler_running"], true);
    assert_eq!(failing["database"]["writable"], false);
    assert_eq!(failing["database"]["waiting_writes"], 1);
    assert!(
        failing["database"]["oldest_waiting_ms"].is_u64(),
        "{failing}"
    );
    // A list has to wait behind it, and does not do so for ever.
    let answer = control.get("/control/v1/calls").await;
    assert_eq!(problem(&answer), (503, "database_unavailable".to_owned()));

    other.execute_batch("COMMIT").unwrap();
    eventually("all is well again", || async {
        control.get("/healthz").await.status == 200
    })
    .await;
}

/// Nothing of what happens is recorded any more. The calls go on being served,
/// and whoever watches the gateway is told.
#[tokio::test]
async fn healthz_tells_when_the_records_are_lost() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let control = Control::new(&gateway).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    assert_eq!(control.get("/healthz").await.status, 200);
    Connection::open(gateway.db())
        .unwrap()
        .execute_batch("DROP TABLE calls")
        .unwrap();

    let body = json!({"model": "smart", "messages": [{"role": "user", "content": "hello"}]});
    let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
    assert_eq!(answer.status, 200);
    eventually("the loss shows", || async {
        control.get("/healthz").await.status == 503
    })
    .await;
    let failing = control.get("/healthz").await.json();
    assert_eq!(failing["status"], "failing");
    assert_eq!(failing["database"]["writable"], false);
    assert_ne!(failing["database"]["failed_writes"], 0);
}

/// A database of its own for the control API, and the connection that holds its
/// lock: until that commits, nothing can be written.
fn locked_store(gateway: &Gateway) -> (Store, Connection) {
    let path = gateway.db().with_file_name("locked.db");
    let options = StoreOptions {
        busy_timeout: Duration::ZERO,
        ..StoreOptions::default()
    };
    let store = Store::open_with(&path, options).unwrap();
    let other = Connection::open(path).unwrap();
    other.execute_batch("BEGIN IMMEDIATE").unwrap();
    (store, other)
}

#[tokio::test]
async fn healthz_tells_when_the_scheduler_is_gone() {
    let gateway = Setup::new(one_node()).start().await;
    let control = Control::new(&gateway).await;
    gateway.scheduler.finish().await;
    let answer = control.get("/healthz").await;
    assert_eq!(answer.status, 503);
    assert_eq!(answer.json()["scheduler_running"], false);
    assert_eq!(answer.json()["database"]["writable"], true);
    let reason = json!({"reason": "test"});
    for answer in [
        control.get("/control/v1/nodes").await,
        control
            .send("POST", "/control/v1/nodes/node-a/wake", &reason)
            .await,
        control.put(&version(1)).await,
    ] {
        assert_eq!(problem(&answer), (503, "gateway_stopping".to_owned()));
    }
}

#[tokio::test]
async fn lists_give_the_newest_first_and_no_secrets() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let control = Control::new(&gateway).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut ids = Vec::new();
    for _ in 0..3 {
        let body = json!({"model": "smart", "messages": [{"role": "user", "content": "a secret"}]});
        let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
        assert_eq!(answer.status, 200);
        ids.insert(
            0,
            answer.headers["x-deceneo-call"]
                .to_str()
                .unwrap()
                .to_owned(),
        );
    }
    gateway.records().await;

    let calls = control.get("/control/v1/calls").await.json();
    let calls = calls["calls"].as_array().unwrap();
    let listed: Vec<&str> = calls.iter().map(|c| c["id"].as_str().unwrap()).collect();
    assert_eq!(listed, ids);
    let call = &calls[0];
    for (field, expected) in [
        ("client", json!("alice")),
        ("class", json!("interactive")),
        ("requested", json!("smart")),
        ("model", json!("model-a")),
        ("node", json!("node-a")),
        ("path", json!(CHAT)),
        ("outcome", json!("ok")),
        ("upstream_status", json!(null)),
        ("tokens_out", json!(3)),
    ] {
        assert_eq!(call[field], expected, "{field}: {call}");
    }
    let two = control.get("/control/v1/calls?limit=2").await.json();
    assert_eq!(two["calls"].as_array().unwrap().len(), 2);

    let nodes = control.get("/control/v1/nodes").await.json();
    assert_eq!(nodes["waiting_calls"], 0);
    assert_eq!(nodes["running_calls"], 0);
    let node = &nodes["nodes"][0];
    assert_eq!(node["id"], "node-a");
    assert_eq!(node["phase"], "online");
    assert_eq!(node["ready"], true);

    let sessions = control.get("/control/v1/sessions").await.json();
    assert_eq!(sessions["sessions"][0]["node"], "node-a");
    assert_eq!(sessions["sessions"][0]["ended_at"], json!(null));

    for list in ["nodes", "calls", "sessions", "commands", "telemetry"] {
        let path = format!("/control/v1/{list}");
        let answer = control.get(&path).await;
        assert_eq!(answer.status, 200);
        for secret in ["a secret", "key-alice", &sha256_hex("key-alice"), TOKEN] {
            assert!(!answer.body.contains(secret), "{list}: {}", answer.body);
        }
        for bad in ["0", "1001", "-1", "many", "", "10&after=5"] {
            let answer = control.get(&format!("{path}?limit={bad}")).await;
            assert_eq!(problem(&answer).0, 422, "{list} {bad:?}");
        }
        let answer = control.get(&format!("{path}?limit=1000")).await;
        assert_eq!(answer.status, 200);
        assert_eq!(control.get(&format!("{path}?page=2")).await.status, 422);
    }
}

/// Who waits and who is served, by name and not only by number.
#[tokio::test]
async fn the_calls_that_wait_and_run_are_listed() {
    let gateway = Setup::new(one_node()).start().await;
    let control = Control::new(&gateway).await;
    let nodes = "/control/v1/nodes";
    let none = control.get(nodes).await.json();
    assert_eq!(
        (&none["waiting"], &none["running"]),
        (&json!([]), &json!([]))
    );

    let class = TrafficClass::Interactive;
    let mut first = gateway.submit("alice", class, "model-a").await;
    gateway.until_waiting(1).await;
    let _second = gateway
        .submit("alice", TrafficClass::Agent, "model-a")
        .await;
    gateway.until_waiting(2).await;
    let answer = control.get(nodes).await.json();
    let waiting = answer["waiting"].as_array().unwrap();
    assert_eq!(waiting.len(), 2, "{answer}");
    assert_eq!(waiting[0]["model"], "model-a");
    assert_eq!(waiting[0]["class"], "interactive");
    assert!(waiting[0]["waited_ms"].is_u64(), "{answer}");
    assert_eq!(waiting[1]["class"], "agent");
    // The limit cuts the lists, not the counts.
    let one = control.get("/control/v1/nodes?limit=1").await.json();
    assert_eq!(one["waiting"].as_array().unwrap().len(), 1);
    assert_eq!(one["waiting"][0]["call"], waiting[0]["call"]);
    assert_eq!(one["waiting_calls"], 2);

    let _agent = gateway.online("node-a", "boot-1").await;
    go(&mut first).await;
    let answer = control.get(nodes).await.json();
    let running = answer["running"].as_array().unwrap();
    let served = running
        .iter()
        .find(|call| call["call"] == waiting[0]["call"]);
    let served = served.unwrap_or_else(|| panic!("{answer}"));
    assert_eq!(served["model"], "model-a");
    assert_eq!(served["node"], "node-a");
    assert_eq!(served["class"], "interactive");
    assert_eq!(answer["running_calls"], running.len());
}

#[tokio::test]
async fn the_latest_sample_of_each_configured_node_is_listed() {
    let nodes = ["node-a", "node-b"].map(|node| (node, NOWHERE.to_owned()));
    let gateway = Setup::new(config(&nodes)).start().await;
    let control = Control::new(&gateway).await;
    let path = "/control/v1/telemetry";
    assert_eq!(control.get(path).await.json(), json!({"telemetry": []}));

    let sample = |degrees: f64| Telemetry {
        cpu_temp_c: Some(degrees),
        wake_on_lan: Some(true),
        ..Telemetry::default()
    };
    // One that is no longer in the configuration has its samples too.
    for node in ["node-b", "node-gone"] {
        let node = node_id(node);
        for minute in 0..3 {
            let at = UnixMs(NOW + minute * 60_000);
            gateway
                .store
                .record_telemetry(&node, at, &sample(40.0 + minute as f64));
        }
    }
    // What was not measured is not there, and is not a zero.
    let data = json!({"cpu_temp_c": 42.0, "wake_on_lan": true});
    let of_b = json!({"node": "node-b", "at": NOW + 120_000, "data": data});
    assert_eq!(control.get(path).await.json(), json!({"telemetry": [of_b]}));

    let first = node_id("node-a");
    gateway
        .store
        .record_telemetry(&first, UnixMs(NOW), &sample(30.0));
    let all = control.get(path).await.json();
    let listed: Vec<&Value> = (0..2)
        .map(|index| &all["telemetry"][index]["node"])
        .collect();
    assert_eq!(listed, ["node-a", "node-b"]);
    let one = control.get(&format!("{path}?limit=1")).await.json();
    assert_eq!(one["telemetry"].as_array().unwrap().len(), 1);
}

#[tokio::test]
async fn a_node_is_woken_and_kept_awake() {
    let gateway = Setup::new(config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]))
    .start()
    .await;
    let control = Control::new(&gateway).await;
    let wake = "/control/v1/nodes/node-a/wake";
    let keep = "/control/v1/nodes/node-a/keep-awake";
    let until = NOW + 60_000;

    let answer = control
        .send("POST", wake, json!({"reason": "maintenance"}))
        .await;
    assert_eq!(answer.status, 202, "{}", answer.body);
    gateway.until_wol(1).await;
    gateway.until_phase("node-a", NodePhase::Waking).await;
    let body = json!({"reason": "maintenance", "until": until});
    let answer = control.send("POST", keep, &body).await;
    assert_eq!(problem(&answer), (409, "not_connected".to_owned()));

    let mut agent = gateway.online("node-a", "boot-1").await;
    let answer = control.send("POST", keep, &body).await;
    assert_eq!(answer.status, 202, "{}", answer.body);
    assert_eq!(answer.json()["phase"], "online");
    match agent.next().await {
        FromGateway::Message(GatewayMessage::KeepAwake {
            reason,
            until: told,
        }) => {
            assert_eq!((reason.as_str(), told), ("maintenance", UnixMs(until)));
        }
        other => panic!("{other:?}"),
    }
    let last = json!({"reason": "x", "until": NOW + DAY});
    assert_eq!(control.send("POST", keep, last).await.status, 202);
    let nothing = Value::Null;
    let answer = control.send("DELETE", keep, &nothing).await;
    assert_eq!(answer.status, 202, "{}", answer.body);
    let expected = json!({"node": "node-a", "phase": "online"});
    assert_eq!(answer.json(), expected);
    for (node, status) in [("node-b", 409), ("node-z", 404), ("NODE%20A", 404)] {
        let path = format!("/control/v1/nodes/{node}/keep-awake");
        let answer = control.send("DELETE", &path, &nothing).await;
        assert_eq!(answer.status, status, "{node}: {}", answer.body);
    }

    for (path, body, expected) in [
        (keep, json!({"reason": "x", "until": NOW}), 422),
        (keep, json!({"reason": "x", "until": NOW - 1}), 422),
        (keep, json!({"reason": "x", "until": NOW + DAY + 1}), 422),
        (keep, json!({"reason": "x", "until": i64::MIN}), 422),
        (keep, json!({"reason": "x"}), 422),
        (keep, json!({"reason": "", "until": until}), 422),
        (wake, json!({"reason": "  "}), 422),
        (wake, json!({"reason": "two\nlines"}), 422),
        (wake, json!({"reason": "x".repeat(201)}), 422),
        (wake, json!({"reason": "x", "force": true}), 422),
        (wake, json!({}), 422),
        ("/control/v1/nodes/node-z/wake", json!({"reason": "x"}), 404),
        (
            "/control/v1/nodes/NODE%20A/wake",
            json!({"reason": "x"}),
            404,
        ),
    ] {
        let answer = control.send("POST", path, &body).await;
        assert_eq!(problem(&answer).0, expected, "{path} {body}");
    }
    let answer = control.send("POST", wake, "not json").await;
    assert_eq!(problem(&answer).0, 422);
}

/// The gateway passes the envelope on as it is, whatever is in it: only the
/// agent can tell whether it is good.
#[tokio::test]
async fn signed_commands_are_forwarded_untouched() {
    use base64::Engine as _;
    use base64::engine::general_purpose::STANDARD;
    let gateway = Setup::new(config(&[
        ("node-a", NOWHERE.to_owned()),
        ("node-b", NOWHERE.to_owned()),
    ]))
    .start()
    .await;
    let control = Control::new(&gateway).await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    // For another node: that is for the agent to refuse.
    let payload = json!({
        "command_id": "c1", "node_id": "node-b", "issued_at": NOW, "expires_at": NOW + 1000,
        "action": {"type": "collect_diagnostics"},
    });
    let readable = STANDARD.encode(payload.to_string());
    for (payload, id) in [(readable.as_str(), json!("c1")), ("?!", json!(null))] {
        let command = json!({"payload": payload, "key_id": "ops", "signature": "not one"});
        let body = json!({"node": "node-a", "command": command});
        let answer = control.send("POST", "/control/v1/commands", &body).await;
        assert_eq!(answer.status, 202, "{}", answer.body);
        assert_eq!(answer.json(), json!({"command_id": id}));
        match agent.next().await {
            FromGateway::Message(GatewayMessage::Command(received)) => {
                assert_eq!(serde_json::to_value(received).unwrap(), command);
            }
            other => panic!("{other:?}"),
        }
    }
    agent
        .send(json!({"type": "command_update", "command_id": "c1",
                     "status": {"type": "rejected"}, "message": "wrong node"}))
        .await;
    eventually("the outcome is listed", || async {
        let list = control.get("/control/v1/commands").await.json();
        let command = &list["commands"][0];
        command["command_id"] == "c1"
            && command["status"] == "rejected"
            && command["message"] == "wrong node"
            && command["node"] == "node-a"
            && command["action"] == "collect_diagnostics"
    })
    .await;

    let command = json!({"payload": readable, "key_id": "ops", "signature": "x"});
    for (body, status) in [
        (json!({"node": "node-z", "command": command}), 404),
        (json!({"node": "node-b", "command": command}), 409),
        (json!({"command": command}), 422),
        (json!({"node": "node-a"}), 422),
        (json!({"node": "node-a", "command": {}}), 422),
    ] {
        let answer = control.send("POST", "/control/v1/commands", &body).await;
        assert_eq!(problem(&answer).0, status, "{body}");
    }
}

#[tokio::test]
async fn a_new_configuration_is_checked_saved_and_used() {
    let gateway = Setup::new(version(5)).start().await;
    let control = Control::new(&gateway).await;
    let active = || gateway.scheduler.config().borrow().version;

    let mut unknown_model = version(6);
    unknown_model["aliases"]["smart"]["model"] = json!("nowhere");
    let mut clear_text = version(6);
    clear_text["nodes"][0]["llama_swap_url"] = json!("http://203.0.113.1:8080");
    let mut unknown_key = version(6);
    unknown_key["polices"] = json!({});
    for (config, reason) in [
        (unknown_model, "nowhere"),
        (clear_text, "in clear"),
        (unknown_key, "polices"),
        (json!({"version": 6}), "clients"),
    ] {
        let answer = control.put(&config).await;
        assert_eq!(problem(&answer), (422, "invalid".to_owned()));
        assert!(answer.body.contains(reason), "{reason}: {}", answer.body);
    }
    // A value in the wrong place may be a key, or its hash: it is not repeated.
    let hash = sha256_hex("key-alice");
    for (pointer, reason) in [
        ("/version", "invalid type, expected u64"),
        ("/clients/0/class", "unknown variant, expected one of"),
        ("/clients/0/enabled", "invalid type, expected a boolean"),
        ("/policy", "invalid type, expected"),
    ] {
        let mut misplaced = version(6);
        misplaced["clients"][0]["enabled"] = json!(true);
        *misplaced.pointer_mut(pointer).unwrap() = json!(hash);
        let answer = control.put(&misplaced).await;
        assert_eq!(problem(&answer), (422, "invalid".to_owned()));
        assert!(answer.body.contains(reason), "{pointer}: {}", answer.body);
        assert!(!answer.body.contains(&hash), "{pointer}: {}", answer.body);
    }
    for stale in [0, 4, 5] {
        let answer = control.put(&version(stale)).await;
        assert_eq!(problem(&answer), (409, "stale_version".to_owned()));
        assert_eq!(answer.json()["error"]["active_version"], 5);
    }
    assert_eq!(active(), 5);
    assert_eq!(gateway.store.saved_config().await.unwrap(), None);

    let mut next = version(9);
    next["policy"]["idle_timeout_s"] = json!(77);
    let answer = control.put(&next).await;
    assert_eq!((answer.status, answer.json()), (200, json!({"version": 9})));
    assert_eq!(active(), 9);
    let saved = gateway.store.saved_config().await.unwrap().unwrap();
    assert_eq!((saved.version, saved.saved_at), (9, UnixMs(NOW)));
    let saved: Value = serde_json::from_str(&saved.document).unwrap();
    assert_eq!(saved["policy"]["idle_timeout_s"], 77);
    let answer = control.put(&version(9)).await;
    assert_eq!(answer.json()["error"]["active_version"], 9);
}

#[tokio::test]
async fn of_two_configurations_at_the_same_time_one_wins() {
    let gateway = Setup::new(version(1)).start().await;
    let control = Control::new(&gateway).await;
    for round in 2..12 {
        let config = version(round);
        let (first, second) = tokio::join!(control.put(&config), control.put(&config));
        let mut statuses = [first.status, second.status];
        statuses.sort_unstable();
        assert_eq!(statuses, [200, 409], "round {round}");
    }
}

/// Used and not saved, it would be gone at the next start and nobody would
/// know.
#[tokio::test]
async fn a_configuration_that_cannot_be_saved_is_not_used() {
    let gateway = Setup::new(version(1)).start().await;
    // A write that cannot be made is at the head of the queue.
    let (store, other) = locked_store(&gateway);
    store.open_session(&node_id("node-a"), UnixMs(1), "test");
    let control = Control::with(&gateway, store.clone(), Duration::from_millis(50)).await;
    let answer = control.put(&version(2)).await;
    assert_eq!(problem(&answer), (503, "database_unavailable".to_owned()));
    assert_eq!(gateway.scheduler.config().borrow().version, 1);

    // Not even when the database is back.
    other.execute_batch("COMMIT").unwrap();
    assert_eq!(within(store.saved_config()).await.unwrap(), None);
    // And then it can be sent again.
    assert_eq!(control.put(&version(2)).await.status, 200);
    assert_eq!(gateway.scheduler.config().borrow().version, 2);
}

/// Saved and not used would be as bad: whoever asks can go away at any time.
#[tokio::test]
async fn a_configuration_is_used_even_if_nobody_waits_for_the_answer() {
    let gateway = Setup::new(version(1)).start().await;
    let (store, other) = locked_store(&gateway);
    store.open_session(&node_id("node-a"), UnixMs(1), "test");
    let control = Control::with(&gateway, store.clone(), WAIT).await;
    let request = control
        .request("PUT", "/control/v1/config")
        .body(version(2).to_string());
    let asking = tokio::spawn(request.send());
    // Time for the request to arrive.
    sleep(Duration::from_millis(100)).await;
    asking.abort();
    let _ = asking.await;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(gateway.scheduler.config().borrow().version, 1);

    other.execute_batch("COMMIT").unwrap();
    eventually("it is used", || async {
        gateway.scheduler.config().borrow().version == 2
    })
    .await;
    let saved = store.saved_config().await.unwrap().unwrap();
    assert_eq!(saved.version, 2);
}

#[tokio::test]
async fn bodies_that_are_too_large_or_stop_arriving_are_refused() {
    let gateway = Setup::new(one_node()).start().await;
    let control = Control::new(&gateway).await;
    let huge = " ".repeat(1024 * 1024 + 1);
    let answer = control.send("PUT", "/control/v1/config", huge).await;
    assert_eq!(problem(&answer), (413, "body_too_large".to_owned()));

    let never = futures_util::stream::pending::<Result<Vec<u8>, std::io::Error>>();
    let request = control
        .request("PUT", "/control/v1/config")
        .body(reqwest::Body::wrap_stream(never));
    let answer = Answer::of(request).await;
    assert_eq!(problem(&answer), (408, "body_timeout".to_owned()));
}
