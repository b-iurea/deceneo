#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The dashboard between a browser and a gateway that answers what the test
//! wants.

mod support;

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use deceneo_proto::{Clock, SystemClock};
use serde_json::{Value, json};
use support::*;
use tokio::net::TcpStream;
use tokio::time::sleep;

/// Everything in the overview but the times.
fn without_times(mut overview: Value) -> Value {
    let entries = overview.as_object_mut().unwrap();
    for time in ["at", "now"] {
        assert!(entries.remove(time).unwrap().is_i64(), "{time}");
    }
    overview
}

#[tokio::test]
async fn everything_the_page_shows_is_in_one_answer() {
    let gateway = FakeGateway::start(all_well).await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let before = SystemClock.now().0;
    let overview = dashboard.overview().await;
    let after = SystemClock.now().0;
    let (at, now) = (&overview["at"], &overview["now"]);
    let (at, now) = (at.as_i64().unwrap(), now.as_i64().unwrap());
    assert!(before <= at && at <= now && now <= after, "{overview}");
    assert_eq!(
        without_times(overview),
        json!({
            "answering": true,
            "nodes": [{"id": "node-a", "phase": "online"}],
            "waiting": [{"call": 2, "waited_ms": 1500}],
            "running": [{"call": 1, "node": "node-a"}],
            "waiting_calls": 1,
            "running_calls": 1,
            "calls": [{"id": "c1"}],
            "sessions": [{"id": 1}],
            "commands": [{"command_id": "k1"}],
            "telemetry": [{"node": "node-a", "at": 5}],
            "health": {"status": "ok"},
            "errors": {},
        })
    );
}

#[tokio::test]
async fn a_part_that_fails_does_not_take_the_others_with_it() {
    let gateway = FakeGateway::start(|path| match path {
        "/control/v1/nodes" => refusal(503, "gateway_stopping"),
        "/control/v1/calls" => refusal(503, "database_unavailable"),
        "/control/v1/sessions" => Reply::Text("<html>not JSON</html>"),
        // JSON, but not a list.
        "/control/v1/commands" => Reply::Json(200, json!({"commands": "none"})),
        // Not a word: it is not passed on.
        "/control/v1/telemetry" => refusal(500, "Something Else"),
        // How a gateway in trouble says which.
        "/healthz" => Reply::Json(503, json!({"status": "failing"})),
        path => all_well(path),
    })
    .await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let expected = json!({
        "answering": true,
        "nodes": null, "waiting": null, "running": null,
        "waiting_calls": null, "running_calls": null,
        "calls": null, "sessions": null, "commands": null, "telemetry": null,
        "health": {"status": "failing"},
        "errors": {
            "nodes": "gateway_stopping",
            "calls": "database_unavailable",
            "sessions": "broken_answer",
            "commands": "broken_answer",
            "telemetry": "broken_answer",
        },
    });
    assert_eq!(without_times(dashboard.overview().await), expected);
}

fn nothing_but(word: &str) -> Value {
    json!({
        "answering": false,
        "nodes": null, "waiting": null, "running": null,
        "waiting_calls": null, "running_calls": null,
        "calls": null, "sessions": null, "commands": null, "telemetry": null, "health": null,
        "errors": {
            "nodes": word, "calls": word, "sessions": word, "commands": word,
            "telemetry": word, "health": word,
        },
    })
}

#[tokio::test]
async fn a_gateway_that_is_not_there_is_said_and_looked_for_again() {
    // Its port is free again when it is dropped.
    let gateway = FakeGateway::start(all_well).await;
    let address = gateway.address;
    let dashboard = Running::before(NOWHERE).await;
    let overview = without_times(dashboard.overview().await);
    assert_eq!(overview, nothing_but("unreachable"));
    // The page does not need it.
    assert_eq!(dashboard.get("/").await.status, 200);

    let dashboard = Running::before(&address.to_string()).await;
    assert_eq!(dashboard.overview().await["answering"], true);
    drop(gateway);
    sleep(Duration::from_millis(1100)).await;
    let overview = without_times(dashboard.overview().await);
    assert_eq!(overview, nothing_but("unreachable"));
}

/// With one part that never comes the others are there after the time limit,
/// and with none the page is told.
#[tokio::test]
async fn a_gateway_that_is_slow_is_not_waited_for() {
    let silent = Arc::new(AtomicBool::new(false));
    let all = Arc::clone(&silent);
    let gateway = FakeGateway::start(move |path| {
        if path == "/control/v1/calls" || all.load(Ordering::SeqCst) {
            Reply::Nothing
        } else {
            all_well(path)
        }
    })
    .await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let asked = Instant::now();
    let overview = dashboard.overview().await;
    assert!(asked.elapsed() < Duration::from_secs(6));
    assert_eq!(overview["answering"], true);
    assert_eq!(overview["errors"], json!({"calls": "timeout"}));
    assert_eq!(overview["nodes"][0]["id"], "node-a");

    silent.store(true, Ordering::SeqCst);
    sleep(Duration::from_millis(1100)).await;
    let overview = without_times(dashboard.overview().await);
    assert_eq!(overview, nothing_but("timeout"));
}

/// Whatever the browser asks, the gateway gets the same questions: only `GET`,
/// only these paths, and nothing that the browser has said.
#[tokio::test]
async fn nothing_the_browser_says_reaches_the_gateway() {
    let gateway = FakeGateway::start(all_well).await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let answer = dashboard
        .send(
            "GET /api/overview?limit=1000&node=sentinel-query HTTP/1.1\r\nHost: localhost\r\n\
             Authorization: Bearer sentinel-other\r\nCookie: sentinel-cookie\r\n\
             X-Forwarded-For: sentinel-address\r\n",
        )
        .await;
    assert_eq!(answer.status, 200);
    assert_eq!(gateway.targets(), QUESTIONS);

    for (method, path, status) in [
        ("POST", "/api/overview", 405),
        ("PUT", "/api/overview", 405),
        ("DELETE", "/", 405),
        ("OPTIONS", "/api/overview", 405),
        ("POST", "/control/v1/nodes/node-a/wake", 404),
        ("GET", "/control/v1/nodes", 404),
        ("GET", "/healthz", 404),
        ("GET", "/api/overview/../../control/v1/config", 404),
        ("GET", "/api", 404),
        ("GET", "/index.html", 404),
        ("GET", "/favicon.ico", 404),
    ] {
        let answer = dashboard.ask(method, path, "localhost").await;
        assert_eq!(answer.status, status, "{method} {path}");
        assert_eq!(answer.body, "", "{method} {path}");
    }
    let asked = gateway.asked();
    assert_eq!(asked.len(), QUESTIONS.len(), "{asked:?}");
    for asked in asked {
        assert_eq!(asked.method, "GET");
        let mut headers = asked.headers;
        headers.sort();
        let expected = [
            ("authorization", format!("Bearer {TOKEN}")),
            ("host", gateway.address.to_string()),
        ];
        assert_eq!(
            headers,
            expected.map(|(name, value)| (name.to_owned(), value))
        );
    }
}

#[tokio::test]
async fn many_tabs_cost_as_much_as_one() {
    let gateway = FakeGateway::start(all_well).await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let ask = || dashboard.overview();
    let started = Instant::now();
    let first = tokio::join!(ask(), ask(), ask(), ask(), ask());
    let again = ask().await;
    // On a machine so busy that it takes longer there may be a second round.
    if started.elapsed() < Duration::from_secs(1) {
        assert_eq!(gateway.targets(), QUESTIONS);
        // The same data, and the time of now.
        assert_eq!(again["at"], first.0["at"]);
        assert!(again["now"].as_i64() >= first.0["now"].as_i64());
    }

    sleep(Duration::from_millis(1100)).await;
    let before = gateway.asked().len();
    let later = ask().await;
    assert_eq!(gateway.asked().len(), before + QUESTIONS.len());
    assert!(later["at"].as_i64() > again["at"].as_i64());
}

/// The one who asked first goes away in the middle: the next is served.
#[tokio::test]
async fn a_tab_that_is_closed_does_not_block_the_others() {
    let gateway = FakeGateway::start(|_| Reply::Nothing).await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let impatient = tokio::time::timeout(Duration::from_millis(200), dashboard.overview()).await;
    assert!(impatient.is_err());
    assert_eq!(dashboard.overview().await["answering"], false);
}

/// The name of another site that leads here (DNS rebinding).
#[tokio::test]
async fn a_request_for_another_name_gets_nothing() {
    let gateway = FakeGateway::start(all_well).await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let paths = ["/", "/app.js", "/style.css", "/api/overview", "/nothing"];
    for host in ["evil.example", "evil.example:7090", "192.0.2.10:7090", ""] {
        for path in paths {
            let answer = dashboard.ask("GET", path, host).await;
            assert_eq!(
                (answer.status, answer.body.as_str()),
                (421, ""),
                "{host} {path}"
            );
        }
    }
    let twice = "GET /api/overview HTTP/1.1\r\nHost: localhost\r\nHost: evil.example\r\n";
    for head in [twice, "GET /api/overview HTTP/1.0\r\n"] {
        let answer = dashboard.send(head).await;
        assert!([400, 421].contains(&answer.status), "{answer:?}");
        assert!(!answer.body.contains("node-a"), "{answer:?}");
    }
    // The name in the first line counts more than the other.
    let elsewhere = "GET http://evil.example/api/overview HTTP/1.1\r\nHost: localhost\r\n";
    let answer = dashboard.send(elsewhere).await;
    assert_eq!((answer.status, answer.body.as_str()), (421, ""));
    assert_eq!(gateway.asked(), []);
    let here = "GET http://localhost:7090/api/overview HTTP/1.1\r\nHost: localhost:7090\r\n";
    assert_eq!(dashboard.send(here).await.status, 200);

    for host in [
        "localhost",
        "localhost:8123",
        "127.0.0.1:7090",
        "[::1]:7090",
    ] {
        let answer = dashboard.ask("GET", "/api/overview", host).await;
        assert_eq!(answer.status, 200, "{host}");
    }
}

#[tokio::test]
async fn every_answer_says_what_the_browser_may_do_with_it() {
    let gateway = FakeGateway::start(all_well).await;
    let dashboard = Running::before(&gateway.address.to_string()).await;
    let from_elsewhere =
        "GET /api/overview HTTP/1.1\r\nHost: localhost\r\nOrigin: http://evil.example\r\n";
    for (answer, status) in [
        (dashboard.get("/").await, 200),
        (dashboard.get("/app.js").await, 200),
        (dashboard.get("/style.css").await, 200),
        (dashboard.get("/api/overview").await, 200),
        (dashboard.ask("HEAD", "/", "localhost").await, 200),
        (dashboard.send(from_elsewhere).await, 200),
        (dashboard.get("/nothing").await, 404),
        (dashboard.ask("POST", "/", "localhost").await, 405),
        (dashboard.ask("GET", "/", "evil.example").await, 421),
    ] {
        assert_eq!(answer.status, status, "{answer:?}");
        for (name, value) in [
            (
                "content-security-policy",
                "default-src 'none'; script-src 'self'; style-src 'self'; connect-src 'self'; \
                 img-src 'self' data:; base-uri 'none'; form-action 'none'; frame-ancestors 'none'",
            ),
            ("x-content-type-options", "nosniff"),
            ("referrer-policy", "no-referrer"),
            ("cache-control", "no-store"),
            ("cross-origin-resource-policy", "same-origin"),
        ] {
            assert_eq!(answer.header(name), Some(value), "{name}: {answer:?}");
        }
        assert!(!answer.head.contains("access-control"), "{answer:?}");
    }
    for (path, kind) in [
        ("/", "text/html; charset=utf-8"),
        ("/app.js", "text/javascript; charset=utf-8"),
        ("/style.css", "text/css; charset=utf-8"),
    ] {
        let answer = dashboard.get(path).await;
        assert_eq!(answer.header("content-type"), Some(kind));
        assert!(!answer.body.is_empty());
    }
}

/// There is no password on loopback, and nothing that looks as if there were.
#[tokio::test]
async fn on_loopback_there_is_no_sign_in() {
    let dashboard = Running::before(NOWHERE).await;
    let page = dashboard.get("/").await;
    assert!(page.body.contains("Now"));
    assert!(!page.body.contains("Sign out") && !page.body.contains("<form"));
    assert_eq!(page.cookie, "");
    for (method, path) in [
        ("GET", "/sign-in"),
        ("POST", "/sign-in"),
        ("POST", "/sign-out"),
    ] {
        let answer = dashboard.ask(method, path, "localhost").await;
        assert_eq!(answer.status, 404, "{method} {path}");
    }
}

/// A browser keeps connections open that it has not used yet.
#[tokio::test]
async fn it_stops_with_a_browser_still_connected() {
    let mut dashboard = Running::before(NOWHERE).await;
    let _unused = TcpStream::connect(dashboard.address).await.unwrap();
    assert_eq!(dashboard.get("/").await.status, 200);
    dashboard.shutdown.cancel();
    within(&mut dashboard.task).await.unwrap().unwrap();
    assert!(TcpStream::connect(dashboard.address).await.is_err());
}
