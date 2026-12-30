#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The dashboard in front of a real gateway: what the page reads is there,
//! under the names it uses.

mod support;

use std::net::SocketAddr;
use std::time::Duration;

use deceneo_dashboard::Dashboard;
use deceneo_dashboard::cli::Arguments;
use deceneo_gateway::nodes::phase_name;
use deceneo_gateway::routing::NodePhase;
use deceneo_gateway::store::Outcome;
use deceneo_sim::FakeOptions;
use serde_json::{Value, json};
use support::*;
use tokio_util::sync::CancellationToken;

async fn start(site: &Site) -> SocketAddr {
    let arguments = Arguments {
        listen: "127.0.0.1:0".parse().unwrap(),
        gateway: site.control_address(),
        token_file: site.dir().join("gateway/token"),
        network: None,
    };
    let dashboard = Dashboard::start(&arguments).await.unwrap();
    let address = dashboard.address().unwrap();
    tokio::spawn(dashboard.run(CancellationToken::new()));
    address
}

async fn get(dashboard: SocketAddr, path: &str) -> Answer {
    let http = reqwest::Client::builder()
        .no_proxy()
        .tls_backend_preconfigured(deceneo_sim::trusting(&[]))
        .build()
        .unwrap();
    let answer = Answer::of(http.get(format!("http://{dashboard}{path}"))).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(!answer.body.contains(TOKEN), "{answer:?}");
    answer
}

/// The entry has these fields, whatever is in them.
fn has(entry: &Value, fields: &[&str]) {
    for field in fields {
        assert!(entry.get(field).is_some(), "no {field}: {entry}");
    }
}

#[tokio::test]
async fn the_dashboard_shows_what_the_real_gateway_does() {
    let site = Site::new().await;
    let dashboard = start(&site).await;
    let overview = async || get(dashboard, "/api/overview").await.json();
    let off = overview().await;
    assert_eq!(off["errors"], json!({}), "{off}");
    assert_eq!(off["nodes"][0]["phase"], "off");
    for list in [
        "waiting",
        "running",
        "calls",
        "sessions",
        "commands",
        "telemetry",
    ] {
        assert_eq!(off[list], json!([]), "{list}");
    }

    assert!(site.chat().await.is_whole());
    site.finished_calls().await;
    site.until_heard("node-a").await;
    // An answer may be a second old.
    eventually("the page has all of it", || async {
        let now = overview().await;
        now["nodes"][0]["loaded"] == "qwen4-35b"
            && now["calls"][0]["outcome"] == "ok"
            && now["commands"][0]["status"] == "succeeded"
            && now["telemetry"][0]["node"] == "node-a"
    })
    .await;
    let on = overview().await;
    assert_eq!(on["errors"], json!({}), "{on}");
    has(
        &on["nodes"][0],
        &[
            "id",
            "phase",
            "cause",
            "never_ready",
            "calls_may_wake",
            "ready",
            "maintenance",
        ],
    );
    has(
        &on["calls"][0],
        &[
            "id",
            "client",
            "requested",
            "model",
            "received_at",
            "dispatched_at",
            "first_byte_at",
            "finished_at",
            "cold_start",
            "tokens_in",
            "tokens_out",
            "upstream_status",
        ],
    );
    let session = &on["sessions"][0];
    assert_eq!(session["wake_reason"], "no_node_online");
    has(
        session,
        &["id", "node", "started_at", "ended_at", "end_reason"],
    );
    has(
        &on["commands"][0],
        &["command_id", "node", "action", "updated_at", "message"],
    );
    has(&on["telemetry"][0], &["at", "data"]);
    assert_eq!(on["health"]["status"], "ok");
    has(&on["health"], &["scheduler_running", "database"]);
}

/// The client is already reading its answer, and the list of the calls knows only
/// that the call has arrived: that it runs is said by `running` alone. The page
/// must not take the one for the other.
#[tokio::test]
async fn a_call_under_way_is_not_over_and_nothing_more() {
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
    let dashboard = start(&site).await;
    site.wake("node-a").await;
    let call = site.call("alice", &streaming()).send();
    let mut answer = within("the answer begins", call).await.unwrap();
    let mut body = Vec::new();
    while !String::from_utf8_lossy(&body).contains("tok1 ") {
        let chunk = within("the first words", answer.chunk()).await.unwrap();
        body.extend_from_slice(&chunk.unwrap());
    }

    let overview = async || get(dashboard, "/api/overview").await.json();
    // An answer may be a second old.
    eventually("the page has the call", || async {
        let now = overview().await;
        now["running_calls"] == 1 && now["calls"][0].is_object()
    })
    .await;
    let now = overview().await;
    assert_eq!(now["running"][0]["node"], "node-a", "{now}");
    assert_eq!(now["waiting"], json!([]), "{now}");
    let call = &now["calls"][0];
    assert_eq!(call["outcome"], "pending", "{call}");
    assert_eq!(call["cold_start"], false, "{call}");
    for unknown in [
        "dispatched_at",
        "first_byte_at",
        "finished_at",
        "tokens_in",
        "tokens_out",
        "upstream_status",
    ] {
        assert_eq!(call[unknown], Value::Null, "{unknown}: {call}");
    }
}

/// A state that the page does not know is shown by its name: true, but not in
/// words.
#[tokio::test]
async fn the_page_has_words_for_every_state() {
    let site = Site::new().await;
    let script = get(start(&site).await, "/app.js").await.body;
    let phases = [
        NodePhase::Off,
        NodePhase::Waking,
        NodePhase::Online,
        NodePhase::ShuttingDown,
        NodePhase::Unreachable,
        NodePhase::Error { retry: false },
        NodePhase::Error { retry: true },
    ];
    let outcomes = [
        Outcome::Pending,
        Outcome::Ok,
        Outcome::UpstreamError(500),
        Outcome::ClientGone,
        Outcome::Expired,
        Outcome::Unservable,
        Outcome::NodeLost,
        Outcome::AnswerCut,
        Outcome::GatewayRestarted,
    ];
    let phases = phases.map(phase_name);
    for word in phases.iter().chain(&outcomes.map(Outcome::name)) {
        assert!(script.contains(&format!("\n  {word}: [")), "{word}");
    }
}
