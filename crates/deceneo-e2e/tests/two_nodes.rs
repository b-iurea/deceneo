#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Two nodes behind one gateway: which one answers, and which one stays off.

mod support;

use std::sync::Arc;
use std::time::Duration;

use deceneo_sim::FakeOptions;
use serde_json::{Value, json};
use support::*;
use tokio::task::JoinHandle;

const OTHER: &str = "test/other-model";

/// `node-a` and `node-b`, both off, with the same two models: `smart` and
/// `other`. A call waits one second before it has a second node woken.
async fn two_nodes(first: NodeOptions, second: NodeOptions, policy: Value) -> Site {
    let mut site = Site::with(SiteOptions {
        nodes: vec![("node-a", first), ("node-b", second)],
        ..SiteOptions::default()
    })
    .await;
    let mut config = site.config.clone();
    config["version"] = json!(2);
    config["clients"].as_array_mut().unwrap().push(json!({
        "id": "night", "class": "batch", "key_sha256": sha256_hex(&client_key("night")),
    }));
    let models = config["models"].as_array_mut().unwrap();
    models.push(json!({"id": "other", "upstream": OTHER}));
    for node in config["nodes"].as_array_mut().unwrap() {
        node["models"].as_array_mut().unwrap().push(json!("other"));
    }
    config["policy"]["interactive"] = json!({"wake_extra_after_s": 1});
    for (name, value) in policy.as_object().unwrap() {
        config["policy"][name] = value.clone();
    }
    let answer = site.put_config(&config).await;
    assert_eq!(answer.status, 200, "{answer:?}");
    site.config = config;
    site
}

fn node(boot_time: Duration, load_time: Duration, token_delay: Duration) -> NodeOptions {
    NodeOptions {
        engine: FakeOptions {
            models: vec![UPSTREAM.to_owned(), OTHER.to_owned()],
            tokens: 3,
            load_time,
            token_delay,
            ..FakeOptions::default()
        },
        boot_time,
        ..NodeOptions::default()
    }
}

fn quick() -> NodeOptions {
    node(Duration::ZERO, Duration::ZERO, Duration::ZERO)
}

fn ask(site: &Site, client: &str, model: &str) -> JoinHandle<Answer> {
    let mut body = streaming();
    body["model"] = json!(model);
    tokio::spawn(Answer::of(site.call(client, &body)))
}

/// The nodes that have served the calls of `client`, one for each call.
async fn served(site: &Site, client: &str) -> Vec<String> {
    let calls = site.finished_calls().await;
    let of_client = calls.iter().filter(|call| call["client"] == client);
    let mut nodes: Vec<String> = of_client
        .map(|call| {
            assert_eq!(call["outcome"], "ok", "{call}");
            call["node"].as_str().unwrap().to_owned()
        })
        .collect();
    nodes.sort();
    nodes
}

/// It takes longer to come up than a call waits before it has a second node
/// woken: the first is on its way, and the second stays off.
#[tokio::test(flavor = "multi_thread")]
async fn a_cold_call_switches_on_one_node() {
    let slow = node(
        Duration::from_millis(1500),
        Duration::from_millis(100),
        Duration::ZERO,
    );
    let site = two_nodes(slow, quick(), json!({})).await;
    let answer = site.chat().await;
    assert!(answer.is_whole(), "{answer:?}");
    assert_eq!(served(&site, "alice").await, ["node-a"]);
    assert_eq!((site.nodes[0].boots(), site.nodes[1].boots()), (1, 0));
    assert_eq!(site.wol.packets().len(), 1);
}

/// One node is busy with a model and somebody wants another: the second node
/// is woken for it, and the two go on side by side.
#[tokio::test(flavor = "multi_thread")]
async fn two_models_are_served_side_by_side() {
    let long = node(Duration::ZERO, Duration::ZERO, Duration::from_millis(900));
    let site = two_nodes(long, quick(), json!({})).await;
    let first = ask(&site, "alice", "smart");
    site.until_loaded("node-a").await;
    let answer = ask(&site, "alice", "other").await.unwrap();
    assert!(answer.is_whole(), "{answer:?}");
    assert!(
        !first.is_finished(),
        "the first was over: nothing is proved"
    );
    assert!(first.await.unwrap().is_whole());
    assert_eq!(served(&site, "alice").await, ["node-a", "node-b"]);
    assert_eq!(site.nodes[1].engine().requests()[0].model, OTHER);
}

/// The first node does not come: the other one answers in its place.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_does_not_come_is_replaced() {
    let dead = node(Duration::from_secs(3600), Duration::ZERO, Duration::ZERO);
    let site = two_nodes(dead, quick(), json!({"wake_timeout_s": 2})).await;
    let answer = site.chat().await;
    assert!(answer.is_whole(), "{answer:?}");
    assert_eq!(served(&site, "alice").await, ["node-b"]);
}

/// A node in maintenance is left alone, and the other one does its work.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_in_maintenance_is_not_used() {
    let site = two_nodes(quick(), quick(), json!({})).await;
    let mut config = site.config.clone();
    config["version"] = json!(3);
    config["nodes"][0]["maintenance"] = json!(true);
    assert_eq!(site.put_config(&config).await.status, 200);
    let answer = site.chat().await;
    assert!(answer.is_whole(), "{answer:?}");
    assert_eq!(served(&site, "alice").await, ["node-b"]);
    assert_eq!(site.nodes[0].boots(), 0);
}

/// Each node is loading a model for a batch call when two people arrive. Each
/// of them has a node of their own at once, and the batch calls end later.
#[tokio::test(flavor = "multi_thread")]
async fn two_people_have_a_node_each_and_the_batch_calls_end_later() {
    let loading = || {
        node(
            Duration::ZERO,
            Duration::from_secs(1),
            Duration::from_millis(100),
        )
    };
    let site = two_nodes(loading(), loading(), json!({})).await;
    for node in ["node-a", "node-b"] {
        site.wake(node).await;
        site.until_ready(node).await;
    }
    let batch = [ask(&site, "night", "smart"), ask(&site, "night", "smart")];
    eventually("both nodes are busy", || async {
        let busy = |node: &Arc<Node>| node.engine().requests().len() == 1;
        site.nodes.iter().all(busy)
    })
    .await;
    let people = [ask(&site, "alice", "other"), ask(&site, "alice", "other")];
    for answer in people.into_iter().chain(batch) {
        let answer = answer.await.unwrap();
        assert!(answer.is_whole(), "{answer:?}");
    }
    assert_eq!(served(&site, "alice").await, ["node-a", "node-b"]);
    let calls = site.finished_calls().await;
    let of = |client: &str| -> Vec<Value> {
        let calls = calls.iter().filter(|call| call["client"] == client);
        calls.cloned().collect()
    };
    for call in of("night") {
        assert_eq!(call["preemptions"], 1, "{call}");
        for person in of("alice") {
            let end = |call: &Value| call["finished_at"].as_i64().unwrap();
            assert!(end(&person) < end(&call), "{person} {call}");
        }
    }
}
