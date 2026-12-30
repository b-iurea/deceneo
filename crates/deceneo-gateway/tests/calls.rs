#![allow(clippy::unwrap_used, clippy::expect_used)]

//! Calls through the whole gateway, from the client's request to the node and
//! back.

mod support;

use std::convert::Infallible;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use bytes::Bytes;
use deceneo_gateway::routing::NodePhase;
use deceneo_gateway::store::Outcome;
use deceneo_proto::{ManualClock, TrafficClass, UnixMs};
use deceneo_sim::{FakeLlamaSwap, FakeOptions, PROMPT_TOKENS};
use futures_util::StreamExt;
use serde_json::{Value, json};
use support::*;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::sync::Notify;
use tokio::time::{sleep, timeout};

fn chat(model: &str) -> Value {
    json!({"model": model, "messages": [{"role": "user", "content": "hi"}]})
}

fn streaming(model: &str) -> Value {
    json!({"model": model, "messages": [], "stream": true})
}

/// Commits a stream almost at once and repeats the state often.
fn hurried(mut setup: Setup) -> Setup {
    setup.api.commit_stream_after = Duration::from_millis(50);
    setup.api.status_interval = Duration::from_millis(40);
    setup
}

#[tokio::test]
async fn warm_call_passes_through() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;

    let body = |model: &str| {
        format!(
            "{{ \"temperature\" : 0.70,\n\t\"model\":  \"{model}\" , \"seed\": 12345678901234567890123,\n \
             \"unknown\": {{\"model\": \"smart\", \"b\":1, \"a\":2}}, \"messages\":[{{\"role\":\"user\",\
             \"content\":\"perch\\u00e9 è\"}}] }}\n"
        )
    };
    let answer = Answer::of(gateway.post(CHAT, "alice", body("smart"))).await;

    assert_eq!(answer.status, 200);
    let expected = direct(&engine, CHAT, chat("gufo/model-a")).await;
    assert_eq!(answer.body, expected.body);
    assert_eq!(answer.headers["content-type"], "application/json");
    assert_eq!(answer.headers["x-deceneo-model"], "model-a");
    assert_eq!(answer.headers["x-deceneo-node"], "node-a");
    let requests = engine.requests();
    assert_eq!(requests[0].path, CHAT);
    assert_eq!(
        std::str::from_utf8(&requests[0].body).unwrap(),
        body("gufo/model-a")
    );

    let record = gateway.record().await;
    assert_eq!(answer.headers["x-deceneo-call"], record.id);
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.requested, "smart");
    assert_eq!(record.model, model_id("model-a"));
    assert_eq!(record.node, Some(node_id("node-a")));
    assert_eq!(record.path, CHAT);
    assert_eq!(record.tokens_in, Some(PROMPT_TOKENS));
    assert_eq!(record.tokens_out, Some(3));
    assert_eq!(record.tokens_cached, None);
    assert!(record.dispatched_at.is_some() && record.first_byte_at.is_some());
    assert_eq!(gateway.wake.count(), 0);
}

#[tokio::test]
async fn variant_is_sent_without_reload() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        load_time: Duration::from_millis(300),
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let mut agent = gateway.online("node-a", "boot-1").await;

    let first = Answer::of(gateway.post(CHAT, "alice", chat("smart"))).await;
    agent.inference(true, &["gufo/model-a"]).await;
    gateway.until_loaded("node-a").await;
    let started = std::time::Instant::now();
    let second = Answer::of(gateway.post(CHAT, "alice", chat("smart-fast"))).await;

    assert_eq!((first.status, second.status), (200, 200));
    assert!(started.elapsed() < Duration::from_millis(250), "reloaded");
    let sent: Vec<String> = engine.requests().into_iter().map(|r| r.model).collect();
    assert_eq!(sent, ["gufo/model-a", "gufo/model-a:fast"]);
    let records = gateway.records().await;
    assert_eq!(records[0].model, records[1].model);
    assert!(records[0].cold_start);
    assert!(!records[1].cold_start);
}

#[tokio::test]
async fn sse_bytes_are_unchanged() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    for path in [CHAT, "/v1/completions", "/v1/responses", MESSAGES] {
        let answer = Answer::of(gateway.post(path, "alice", streaming("smart"))).await;
        let expected = direct(&engine, path, streaming("gufo/model-a")).await;
        assert_eq!(answer.status, 200, "{path}");
        assert_eq!(answer.headers["content-type"], "text/event-stream");
        assert_eq!(answer.headers["cache-control"], "no-cache");
        assert_eq!(answer.headers["x-deceneo-node"], "node-a");
        assert!(expected.body.len() > 100 && answer.complete);
        assert_eq!(answer.body, expected.body, "{path}");
    }
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::Ok);
        assert_eq!(record.tokens_in, Some(PROMPT_TOKENS), "{}", record.path);
        assert_eq!(record.tokens_out, Some(3), "{}", record.path);
    }
}

/// The query goes with the path, and what is not an inference call does not
/// go at all.
#[tokio::test]
async fn paths_that_do_not_generate_ignore_stream() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    for path in [
        "/v1/embeddings",
        "/v1/messages/count_tokens",
        "/v1/messages?beta=true",
    ] {
        let mut body = streaming("smart");
        body["stream"] = json!(path != "/v1/messages?beta=true");
        let answer = Answer::of(gateway.post(path, "alice", body)).await;
        assert_eq!(answer.status, 200, "{path}");
        assert_eq!(answer.headers["content-type"], "application/json");
    }
    let answer = Answer::of(gateway.post("/v1/images", "alice", chat("smart"))).await;
    assert_eq!(answer.status, 404);
    assert_eq!(answer.json()["error"]["code"], "unknown_path");
    let answer = Answer::of(gateway.http.get(format!("{}{CHAT}", gateway.url))).await;
    assert_eq!(answer.status, 405);
    let paths: Vec<String> = engine.requests().into_iter().map(|r| r.path).collect();
    assert_eq!(
        paths,
        ["/v1/embeddings", "/v1/messages/count_tokens", MESSAGES]
    );
}

#[tokio::test]
async fn cold_streaming_call_reports_states() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        load_time: Duration::from_millis(100),
        ..engine_options()
    })
    .await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url())])))
        .start()
        .await;

    let mut response = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    // The node is still off: nobody has woken it but the packet.
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    assert!(!response.headers().contains_key("x-deceneo-node"));
    assert_eq!(gateway.wake.count(), 1);
    let mut body = read_until(&mut response, "\"waking\"").await;
    // It is repeated while nothing changes.
    body += &read_until(&mut response, "\"waking\"").await;

    let mut agent = gateway.agent("node-a", "boot-1").await;
    body += &read_until(&mut response, "\"connected\"").await;
    agent.inference(true, &[]).await;
    body += &read_until(&mut response, "[DONE]\n\n").await;
    assert!(within(response.chunk()).await.unwrap().is_none());

    let answer = Answer {
        status: 200,
        headers: response.headers().clone(),
        body,
        complete: true,
    };
    let mut states = answer.states();
    states.dedup();
    assert_eq!(states, ["waking", "connected", "loading"]);
    assert!(answer.body.contains("\"node\":\"node-a\""));
    let expected = direct(&engine, CHAT, streaming("gufo/model-a")).await;
    assert_eq!(answer.content(), expected.body);

    let record = gateway.record().await;
    assert_eq!(record.outcome, Outcome::Ok);
    assert!(record.cold_start);
    assert_eq!(record.tokens_out, Some(3));
}

/// The engine is slow to write its first token: the client hears that the
/// call is being worked on.
#[tokio::test]
async fn slow_first_token_is_reported_as_processing() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(150),
        tokens: 1,
        ..engine_options()
    })
    .await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url())])))
        .start()
        .await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    agent.inference(true, &["gufo/model-a"]).await;
    gateway.until_loaded("node-a").await;

    let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
    // A node was at work when the stream started, but another might have
    // answered in the end: only the comments name it.
    assert!(!answer.headers.contains_key("x-deceneo-node"));
    assert!(answer.body.contains("\"node\":\"node-a\""));
    let mut states = answer.states();
    assert!(states.len() > 1);
    states.dedup();
    assert_eq!(states, ["processing"]);
    let expected = direct(&engine, CHAT, streaming("gufo/model-a")).await;
    assert_eq!(answer.content(), expected.body);
    assert!(!gateway.record().await.cold_start);
}

#[tokio::test]
async fn cold_non_streaming_call_waits() {
    let engine = engine().await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url())])))
        .start()
        .await;
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    gateway.until_wol(1).await;
    sleep(Duration::from_millis(100)).await;
    assert!(!call.is_finished());

    let _agent = gateway.online("node-a", "boot-1").await;
    let answer = within(call).await.unwrap();
    assert_eq!(answer.status, 200);
    let expected = direct(&engine, CHAT, chat("gufo/model-a")).await;
    assert_eq!(answer.body, expected.body);
    assert!(gateway.record().await.cold_start);
}

/// An engine that has none of the models of the configuration.
async fn ignorant_engine() -> FakeLlamaSwap {
    FakeLlamaSwap::start(FakeOptions {
        models: vec!["other".to_owned()],
        ..FakeOptions::default()
    })
    .await
}

#[tokio::test]
async fn fast_dispatch_keeps_upstream_status() {
    let engine = ignorant_engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    for body in [chat("smart"), streaming("smart")] {
        let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
        assert_eq!(answer.status, 404);
        let error = answer.json()["error"].clone();
        assert_eq!(error["message"], "no router for requested model");
        assert_eq!(answer.headers["content-type"], "application/json");
    }
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::UpstreamError(404));
        assert_eq!(record.tokens_out, None);
    }
}

#[tokio::test]
async fn engine_refusal_after_stream_started_is_in_band() {
    let long = "x".repeat(10_000);
    let engine = ScriptedEngine::start(move |number| {
        let message = if number == 0 {
            "too many tokens"
        } else {
            &long
        };
        let body = json!({"error": {"message": message, "code": 400}}).to_string();
        (StatusCode::BAD_REQUEST, body).into_response()
    })
    .await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url.clone())])))
        .start()
        .await;
    let first = gateway.spawn(CHAT, "alice", streaming("smart"));
    let second = gateway.spawn(MESSAGES, "alice", streaming("smart"));
    gateway.until_waiting(2).await;
    sleep(Duration::from_millis(70)).await;
    let _agent = gateway.online("node-a", "boot-1").await;

    let (first, second) = (within(first).await.unwrap(), within(second).await.unwrap());
    let mut messages = Vec::new();
    for answer in [&first, &second] {
        assert_eq!(answer.status, 200);
        assert!(answer.complete);
        assert!(!answer.body.contains("[DONE]"));
        let content = answer.content();
        let data = content.lines().find_map(|line| line.strip_prefix("data: "));
        let data: Value = serde_json::from_str(data.unwrap()).unwrap();
        messages.push(data["error"]["message"].as_str().unwrap().to_owned());
    }
    messages.sort();
    assert_eq!(messages[0], "too many tokens");
    assert!(messages[1].starts_with("xxx") && messages[1].len() < 2000);
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::UpstreamError(400));
    }
}

/// The client has been promised a stream, and the engine answers with
/// something else: in a stream that would look like an empty answer.
#[tokio::test]
async fn whole_answer_after_stream_started_is_an_error() {
    let engine = ScriptedEngine::start(|_| {
        let json = [("content-type", "application/json")];
        (json, "{\"choices\":[]}").into_response()
    })
    .await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url.clone())])))
        .start()
        .await;
    let call = gateway.spawn(CHAT, "alice", streaming("smart"));
    gateway.until_wol(1).await;
    sleep(Duration::from_millis(70)).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let answer = within(call).await.unwrap();
    let content = answer.content();
    assert!(content.starts_with("data: {\"error\":"), "{answer:?}");
    assert!(content.contains("engine_error"));
    assert_eq!(gateway.record().await.outcome, Outcome::UpstreamError(200));

    // Before any promise it is simply the answer.
    let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
    assert_eq!(answer.body, "{\"choices\":[]}");
}

/// The engine has refused the call and is slow to say why.
#[tokio::test]
async fn refusal_that_never_ends_is_reported_without_its_message() {
    let engine = ScriptedEngine::start(|_| {
        let mut response = hanging(Some("{\"error\":{\"message\":\"half"));
        *response.status_mut() = StatusCode::BAD_REQUEST;
        response
    })
    .await;
    let mut setup = hurried(Setup::new(config(&[("node-a", engine.url.clone())])));
    setup.api.refusal_timeout = Duration::from_millis(50);
    let gateway = setup.start().await;
    let call = gateway.spawn(CHAT, "alice", streaming("smart"));
    gateway.until_wol(1).await;
    sleep(Duration::from_millis(70)).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let answer = within(call).await.unwrap();
    assert!(answer.complete);
    let content = answer.content();
    let data: Value = serde_json::from_str(content.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(data["error"]["code"], "engine_error");
    let message = data["error"]["message"].as_str().unwrap();
    assert!(
        message.contains("400") && !message.contains("half"),
        "{message}"
    );
    assert_eq!(gateway.record().await.outcome, Outcome::UpstreamError(400));
}

/// The client asked for a stream and got the answer in one piece: the counts
/// are where they are in such an answer.
#[tokio::test]
async fn counts_are_read_as_the_engine_sends_them() {
    let engine = ScriptedEngine::start(|_| {
        let json = [("content-type", "application/json")];
        // Over several lines, none of which can be read by itself.
        let body = "{\n\"usage\": {\n\"prompt_tokens\": 7,\n\"completion_tokens\": 2\n}\n}";
        (json, body).into_response()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
    assert_eq!(answer.status, 200);
    let record = gateway.record().await;
    assert_eq!((record.tokens_in, record.tokens_out), (Some(7), Some(2)));
}

#[tokio::test]
async fn error_after_stream_started_is_in_band() {
    let engine = engine().await;
    let mut config = config(&[("node-a", engine.url())]);
    config["policy"] = json!({"interactive": {"max_wait_s": 1}});
    let gateway = hurried(Setup::new(config)).start().await;
    let openai = gateway.spawn(CHAT, "alice", streaming("smart"));
    let anthropic = gateway.spawn(MESSAGES, "alice", streaming("smart"));
    let whole = gateway.spawn(CHAT, "alice", chat("smart"));

    let openai = within(openai).await.unwrap();
    assert_eq!(openai.status, 200);
    assert!(!openai.states().is_empty() && openai.complete);
    let event = openai.content();
    let data: Value = serde_json::from_str(event.strip_prefix("data: ").unwrap()).unwrap();
    assert_eq!(data["error"]["code"], "wait_expired");

    let anthropic = within(anthropic).await.unwrap();
    assert_eq!(anthropic.status, 200);
    let event = anthropic.content();
    let data = event.strip_prefix("event: error\ndata: ").unwrap();
    let data: Value = serde_json::from_str(data).unwrap();
    assert_eq!(data["type"], "error");
    assert_eq!(data["error"]["type"], "timeout_error");

    let whole = within(whole).await.unwrap();
    assert_eq!(whole.status, 504);
    assert_eq!(whole.json()["error"]["code"], "wait_expired");

    assert_eq!(engine.requests(), []);
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::Expired);
        assert_eq!(record.node, None);
    }
}

#[tokio::test]
async fn rejects() {
    let engine = engine().await;
    let mut config = config(&[("node-a", engine.url())]);
    config["policy"] = json!({"system": {"max_queue": 1}});
    let mut setup = Setup::new(config);
    setup.api.max_body_bytes = 2000;
    let gateway = setup.start().await;
    let waiting = gateway.submit("system", TrafficClass::System, "model-a");
    let _waiting = waiting.await;

    let good = chat("smart").to_string();
    let big = json!({"model": "smart", "x": "y".repeat(2000)}).to_string();
    let twice = r#"{"model":"small","messages":[],"model":"smart"}"#;
    // Client, body, status, code, type in Anthropic's format.
    let cases: [(&str, &str, u16, &str, &str); 11] = [
        ("", &good, 401, "invalid_api_key", "authentication_error"),
        (
            "nobody",
            &good,
            401,
            "invalid_api_key",
            "authentication_error",
        ),
        (
            "carl",
            &good,
            401,
            "invalid_api_key",
            "authentication_error",
        ),
        ("dora", &good, 403, "model_not_allowed", "permission_error"),
        (
            "alice",
            r#"{"model":"gufo/model-a"}"#,
            404,
            "model_not_found",
            "not_found_error",
        ),
        (
            "alice",
            "hello",
            400,
            "invalid_body",
            "invalid_request_error",
        ),
        ("alice", "{}", 400, "missing_model", "invalid_request_error"),
        (
            "alice",
            twice,
            400,
            "duplicate_field",
            "invalid_request_error",
        ),
        (
            "dora",
            twice,
            400,
            "duplicate_field",
            "invalid_request_error",
        ),
        ("alice", &big, 413, "body_too_large", "request_too_large"),
        ("system", &good, 429, "queue_full", "rate_limit_error"),
    ];
    for (client, body, status, code, kind) in cases {
        for path in [CHAT, MESSAGES] {
            let case = format!("{client} {status} {code} {path}");
            let mut request = gateway
                .http
                .post(format!("{}{path}", gateway.url))
                .body(body.to_owned());
            if !client.is_empty() {
                request = request.header("x-api-key", format!("key-{client}"));
            }
            let answer = Answer::of(request).await;
            assert_eq!(answer.status, status, "{case}");
            assert_eq!(answer.headers["content-type"], "application/json", "{case}");
            assert_eq!(
                answer.headers.contains_key("retry-after"),
                status == 429,
                "{case}"
            );
            let error = answer.json()["error"].clone();
            assert!(error["message"].as_str().unwrap().len() > 10, "{case}");
            if path == CHAT {
                assert_eq!(error["code"], code, "{case}");
            } else {
                assert_eq!(answer.json()["type"], "error", "{case}");
                assert_eq!(error["type"], kind, "{case}");
            }
        }
    }
    // Nothing reached a node, and only the call that waits has a row.
    assert_eq!(engine.requests(), []);
    assert_eq!(gateway.store.recent_calls(100).await.unwrap().len(), 1);
}

/// A body of unknown length is cut off too.
#[tokio::test]
async fn body_without_length_is_limited() {
    let engine = engine().await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    setup.api.max_body_bytes = 100_000;
    let gateway = setup.start().await;
    let piece = Bytes::from(vec![b' '; 64 * 1024]);
    let pieces = futures_util::stream::iter(vec![piece; 4]).map(Ok::<_, std::io::Error>);
    let request = gateway.post(CHAT, "alice", "");
    let request = request.body(reqwest::Body::wrap_stream(pieces));
    assert_eq!(Answer::of(request).await.status, 413);
}

/// Part of a body has arrived and nothing more comes. The client is told, in
/// the words of its API, and what it was taking up can be used by others.
#[tokio::test]
async fn a_body_that_stops_arriving_is_given_up_on() {
    const HELD: usize = 90_000;
    let engine = engine().await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    setup.api.max_buffered_bytes = 100_000;
    setup.api.body_timeout = Duration::from_millis(300);
    let gateway = setup.start().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let address = gateway.url.strip_prefix("http://").unwrap();
    let large = json!({"model": "smart", "messages": [], "x": "x".repeat(20_000)});
    for (path, code) in [
        (CHAT, Some("body_timeout")),
        // Anthropic's format has no code.
        (MESSAGES, None),
    ] {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let head = format!(
            "POST {path} HTTP/1.1\r\nhost: gateway\r\nx-api-key: key-alice\r\n\
             content-length: {}\r\n\r\n",
            HELD + 1
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        stream.write_all(&vec![b' '; HELD]).await.unwrap();
        // While it is held there is no room for another.
        eventually("the memory is taken", || async {
            Answer::of(gateway.post(CHAT, "alice", &large)).await.status == 429
        })
        .await;

        let mut answer = String::new();
        within(stream.read_to_string(&mut answer)).await.unwrap();
        assert!(answer.starts_with("HTTP/1.1 408 "), "{answer}");
        let body: Value = serde_json::from_str(answer.split_once("\r\n\r\n").unwrap().1).unwrap();
        assert_eq!(body["error"]["type"], "invalid_request_error", "{body}");
        assert_eq!(body["error"]["code"].as_str(), code, "{body}");
        assert_eq!(
            Answer::of(gateway.post(CHAT, "alice", &large)).await.status,
            200
        );
    }
}

/// Slow is not the same as stopped.
#[tokio::test]
async fn a_body_that_is_slow_and_goes_on_is_read_to_its_end() {
    let engine = engine().await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    setup.api.body_timeout = Duration::from_millis(200);
    let gateway = setup.start().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    // Three times as long as it may be silent.
    let body = chat("smart").to_string().into_bytes();
    let pieces: Vec<Bytes> = body
        .chunks(body.len().div_ceil(12))
        .map(Bytes::copy_from_slice)
        .collect();
    let pieces = futures_util::stream::iter(pieces).then(|piece| async {
        sleep(Duration::from_millis(50)).await;
        Ok::<_, std::io::Error>(piece)
    });
    let request = gateway.post(CHAT, "alice", "");
    let request = request.body(reqwest::Body::wrap_stream(pieces));
    assert_eq!(Answer::of(request).await.status, 200);
}

/// Simple clients send everything before they read anything. If the gateway
/// closed the connection as soon as it had decided, they would find it reset
/// and never learn why.
#[tokio::test]
async fn refusal_reaches_a_client_that_is_still_sending() {
    const LENGTH: usize = 7 * 1024 * 1024;
    let engine = engine().await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    setup.api.max_body_bytes = 1024 * 1024;
    let gateway = setup.start().await;
    let address = gateway.url.strip_prefix("http://").unwrap();
    for (key, status) in [("key-alice", 413), ("key-nobody", 401)] {
        let mut stream = TcpStream::connect(address).await.unwrap();
        let head = format!(
            "POST {CHAT} HTTP/1.1\r\nhost: gateway\r\nx-api-key: {key}\r\n\
             connection: close\r\ncontent-length: {LENGTH}\r\n\r\n"
        );
        stream.write_all(head.as_bytes()).await.unwrap();
        within(stream.write_all(&vec![b' '; LENGTH])).await.unwrap();
        let mut answer = String::new();
        within(stream.read_to_string(&mut answer)).await.unwrap();
        assert!(
            answer.starts_with(&format!("HTTP/1.1 {status} ")),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn disconnect_while_queued_removes_call() {
    let engine = engine().await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url())])))
        .start()
        .await;
    // One whose response has not begun, one whose stream has.
    let whole = gateway.spawn(CHAT, "alice", chat("smart"));
    let mut stream = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    read_until(&mut stream, "waking").await;
    gateway.until_waiting(2).await;
    whole.abort();
    drop(stream);
    gateway.until_waiting(0).await;

    let _agent = gateway.online("node-a", "boot-1").await;
    sleep(Duration::from_millis(50)).await;
    assert_eq!(engine.requests(), []);
    let records = gateway.records().await;
    assert_eq!(records.len(), 2);
    for record in records {
        assert_eq!(record.outcome, Outcome::ClientGone);
        assert!(record.finished_at.is_some());
    }
}

#[tokio::test]
async fn disconnect_while_streaming_cancels_upstream() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(100),
        tokens: 100,
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut response = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    read_until(&mut response, "tok0").await;
    drop(response);
    eventually("the node is told", || async { engine.cancelled() == 1 }).await;
    gateway.until_active(0).await;

    // The same for an answer that has not begun.
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    eventually("the node works", || async { engine.in_flight() == 1 }).await;
    call.abort();
    eventually("the node is told", || async { engine.cancelled() == 2 }).await;
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::ClientGone);
        assert_eq!(record.node, Some(node_id("node-a")));
    }
}

/// Many clients close the connection as soon as they have read the last
/// event, without waiting for the end of the stream.
#[tokio::test]
async fn leaving_after_the_last_event_is_not_leaving_early() {
    let last = "data: {\"choices\":[],\"usage\":{\"prompt_tokens\":7,\"completion_tokens\":2}}\n\ndata: [DONE]\n\n";
    let engine = ScriptedEngine::start(move |_| hanging(Some(last))).await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut response = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    read_until(&mut response, "[DONE]").await;
    drop(response);
    let record = gateway.record().await;
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!((record.tokens_in, record.tokens_out), (Some(7), Some(2)));
}

#[tokio::test]
async fn batch_is_preempted_and_completes_later() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(50),
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let batch = gateway.spawn(CHAT, "batch", chat("smart"));
    eventually("the node works", || async { engine.in_flight() == 1 }).await;

    let interactive = Answer::of(gateway.post(CHAT, "alice", chat("small"))).await;
    assert_eq!(interactive.status, 200);
    assert!(!batch.is_finished());
    assert_eq!(engine.cancelled(), 1);

    let batch = within(batch).await.unwrap();
    assert_eq!(batch.status, 200);
    let expected = direct(&engine, CHAT, chat("gufo/model-a")).await;
    assert_eq!(batch.body, expected.body);
    let records = gateway.records().await;
    assert_eq!(records[0].preemptions, 1);
    assert_eq!(records[0].outcome, Outcome::Ok);
    assert_eq!(records[1].preemptions, 0);
}

/// The batch call has shown its client the state of the wait, but nothing
/// of the answer: it can still be interrupted, and the stream goes on.
#[tokio::test]
async fn preempted_stream_goes_on_with_states() {
    const ANSWER: &str = "data: {\"text\":\"one\"}\n\ndata: [DONE]\n\n";
    // The first attempt gets no further than its headers, however long the
    // interactive call takes to arrive.
    let engine = ScriptedEngine::start(|number| match number {
        0 => hanging(None),
        1 => ([("content-type", "application/json")], "{}").into_response(),
        _ => ([("content-type", "text/event-stream")], ANSWER).into_response(),
    })
    .await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url.clone())])))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut batch = within(gateway.post(CHAT, "batch", streaming("smart")).send())
        .await
        .unwrap();
    let mut body = read_until(&mut batch, "loading").await;
    let interactive = gateway.spawn(CHAT, "alice", chat("smart"));
    body += &read_until(&mut batch, "queued").await;
    body += &read_until(&mut batch, "[DONE]\n\n").await;
    assert_eq!(within(interactive).await.unwrap().body, "{}");
    let answer = Answer {
        status: 200,
        headers: batch.headers().clone(),
        body,
        complete: true,
    };
    assert_eq!(answer.content(), ANSWER);
    assert_eq!(gateway.records().await[0].preemptions, 1);
}

/// An interactive call arrives just as a batch answer begins. Whoever wins,
/// each client reads exactly one whole answer.
#[tokio::test]
async fn preemption_races_with_first_byte() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(2),
        ..engine_options()
    })
    .await;
    let mut config = config(&[("node-a", engine.url())]);
    config["policy"] = json!({"max_preemptions": 255});
    let gateway = Setup::new(config).start().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let expected = direct(&engine, CHAT, streaming("gufo/model-a")).await.body;
    let whole = direct(&engine, CHAT, chat("gufo/model-a")).await.body;

    let started = std::time::Instant::now();
    let mut rounds = 0;
    let mut wait = Duration::from_millis(1);
    // Even on a slow machine, until it has gone both ways.
    let (mut early, mut late) = (false, false);
    while started.elapsed() < Duration::from_millis(if early && late { 900 } else { 1800 }) {
        let batch = gateway.spawn(CHAT, "batch", streaming("smart"));
        gateway.until_active(1).await;
        sleep(wait).await;
        let interactive = gateway.spawn(CHAT, "alice", chat("smart"));
        let timed = async |call: tokio::task::JoinHandle<Answer>| {
            (within(call).await.unwrap(), std::time::Instant::now())
        };
        let ((batch, batch_end), (interactive, interactive_end)) =
            tokio::join!(timed(batch), timed(interactive));
        assert!(batch.complete);
        assert_eq!((batch.status, &batch.body), (200, &expected));
        assert_eq!((interactive.status, &interactive.body), (200, &whole));
        // There is one place: who is served first ends first. The next round
        // corrects the time, which stays near that of the first token.
        if interactive_end < batch_end {
            early = true;
            wait += wait / 4 + Duration::from_micros(50);
        } else {
            late = true;
            wait = wait * 3 / 4;
        }
        rounds += 1;
    }
    let records = gateway.records().await;
    assert!(records.iter().all(|call| call.outcome == Outcome::Ok));
    let preempted = records.iter().filter(|call| call.preemptions > 0).count();
    // Both ways must have happened, or nothing was tested.
    assert!(
        preempted > 0 && preempted < rounds,
        "{preempted} preempted in {rounds} rounds"
    );
}

/// Both arrive together: the batch call is sent to the node and taken back
/// before whoever serves it has had the time to look. Returns how often it was
/// taken back.
async fn preempt_before_go_is_read() -> usize {
    let engine = engine().await;
    let mut config = config(&[("node-a", engine.url())]);
    config["policy"] = json!({"max_preemptions": 255});
    let gateway = Setup::new(config).start().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let started = std::time::Instant::now();
    let mut rounds = 0;
    while rounds < 100 && started.elapsed() < Duration::from_millis(700) {
        let batch = gateway.spawn(CHAT, "batch", chat("smart"));
        let interactive = gateway.spawn(CHAT, "alice", chat("small"));
        let both = async { tokio::join!(batch, interactive) };
        let Ok((batch, interactive)) = timeout(Duration::from_secs(1), both).await else {
            let snapshot = gateway.scheduler.snapshot().await;
            let requests = engine.in_flight();
            panic!("stuck in round {rounds}, {requests} requests at the engine: {snapshot:?}");
        };
        assert_eq!(
            (batch.unwrap().status, interactive.unwrap().status),
            (200, 200)
        );
        rounds += 1;
    }
    // The client has its answer a moment before the scheduler hears of it.
    gateway.until_active(0).await;
    gateway.until_waiting(0).await;
    let records = gateway.records().await;
    assert!(records.iter().all(|call| call.outcome == Outcome::Ok));
    records.iter().filter(|call| call.preemptions > 0).count()
}

#[tokio::test]
async fn preempted_before_go_is_read() {
    // On one thread the order is always the same.
    assert!(preempt_before_go_is_read().await > 0);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn preempted_before_go_is_read_on_many_threads() {
    // It happens in most rounds, but on a busy machine there are few of them.
    preempt_before_go_is_read().await;
}

/// A shutdown does not wait for the calls: llama-swap is paused under them,
/// and refuses them in a different way for each point they have got to.
#[tokio::test]
async fn calls_stopped_by_a_shutdown_are_requeued() {
    let never = Duration::from_secs(60);
    let loading = || FakeOptions {
        load_time: never,
        ..engine_options()
    };
    let running = || FakeOptions {
        token_delay: never,
        ..engine_options()
    };
    let cases = [
        ("loading, whole", loading(), chat("smart")),
        ("loading, streamed", loading(), streaming("smart")),
        ("running, whole", running(), chat("smart")),
        ("running, streamed", running(), streaming("smart")),
    ];
    for (case, options, body) in cases {
        let first = FakeLlamaSwap::start(options).await;
        let gateway = Setup::new(config(&[("node-a", first.url())])).start().await;
        let mut agent = gateway.online("node-a", "boot-1").await;
        let call = gateway.spawn(CHAT, "alice", body);
        eventually("the node works", || async { first.in_flight() == 1 }).await;

        // The gateway must know before the node refuses the call: the two
        // travel on different connections.
        agent.shutting_down().await;
        gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
        let pause = http_client().post(format!("{}/api/models/pause", first.url()));
        within(pause.send()).await.unwrap();
        // Back in the queue, and the node is asked to come back.
        gateway.until_waiting(1).await;
        gateway.until_wol(1).await;
        assert!(!call.is_finished(), "{case}");
        drop(agent);

        let second = engine().await;
        gateway
            .replace_config(config(&[("node-a", second.url())]))
            .await;
        let _agent = gateway.online("node-a", "boot-2").await;
        let answer = within(call).await.unwrap();
        assert_eq!(answer.status, 200, "{case}: {answer:?}");
        assert!(answer.body.contains("tok2"), "{case}: {answer:?}");
        assert_eq!(gateway.record().await.outcome, Outcome::Ok, "{case}");
    }
}

/// Nobody has paused it: what it says is the answer, and it is not asked
/// twice.
#[tokio::test]
async fn failing_engine_is_not_tried_again() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        load_time: Duration::from_secs(60),
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    eventually("the model is loading", || async { engine.in_flight() == 1 }).await;
    engine.kill_engine();
    let answer = within(call).await.unwrap();
    assert_eq!(answer.status, 500, "{answer:?}");
    let says = "upstream command exited prematurely";
    assert!(answer.body.contains(says), "{answer:?}");
    assert_eq!(engine.requests().len(), 1);

    // An empty 502 is llama-swap's; any other error is the engine's own.
    for (status, says) in [(500, ""), (502, "oops"), (503, "{\"error\":{}}")] {
        let engine = ScriptedEngine::start(move |_| {
            (StatusCode::from_u16(status).unwrap(), says).into_response()
        })
        .await;
        let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
            .start()
            .await;
        let _agent = gateway.online("node-a", "boot-1").await;
        for body in [chat("smart"), streaming("smart")] {
            let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
            assert_eq!((answer.status, answer.body.as_str()), (status, says));
            assert_eq!(answer.headers["x-deceneo-node"], "node-a");
        }
        assert_eq!(engine.received().len(), 2);
        for record in gateway.records().await {
            assert_eq!(record.outcome, Outcome::UpstreamError(status));
        }
    }
}

/// llama-swap answers 502 with nothing in it when the engine behind it did not
/// answer. The call is tried once more and no more than that, and the client
/// is told in words.
#[tokio::test]
async fn call_that_the_engine_did_not_answer_is_tried_once_more() {
    let engine = ScriptedEngine::start(|number| match number {
        1 => "{\"choices\":[]}".into_response(),
        3 => events(&[PIECE, LAST_PIECE]),
        _ => StatusCode::BAD_GATEWAY.into_response(),
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    for (times, body) in [(2, chat("smart")), (4, streaming("smart"))] {
        let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
        assert_eq!(answer.status, 200, "{answer:?}");
        assert!(answer.body.contains("choices"), "{answer:?}");
        assert_eq!(engine.received().len(), times);
    }
    for (times, body) in [(6, chat("smart")), (8, streaming("smart"))] {
        let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
        assert_eq!(answer.status, 502, "{answer:?}");
        let error = &answer.json()["error"];
        assert_eq!(error["code"], "answer_cut");
        let message = error["message"].as_str().unwrap();
        assert!(message.contains("tried twice"), "{message}");
        assert_eq!(engine.received().len(), times);
    }
    let outcomes: Vec<_> = gateway.records().await.iter().map(|r| r.outcome).collect();
    let (ok, cut) = (Outcome::Ok, Outcome::AnswerCut);
    assert_eq!(outcomes, [ok, ok, cut, cut]);
}

/// llama-swap takes a moment to notice that an engine has died, and until then
/// every call it is given is lost. Those that wait must not be given to it,
/// whether or not the one it was serving can be tried again.
#[tokio::test]
async fn engine_that_dies_does_not_take_the_queue_with_it() {
    for first_streams in [true, false] {
        let engine = FakeLlamaSwap::start(FakeOptions {
            token_delay: Duration::from_millis(100),
            notice_time: Duration::from_millis(300),
            ..engine_options()
        })
        .await;
        let mut setup = Setup::new(config(&[("node-a", engine.url())]));
        setup.scheduler.failure_pause = Duration::from_millis(500);
        let gateway = setup.start().await;
        let _agent = gateway.online("node-a", "boot-1").await;

        let (begun, whole, others) = if first_streams {
            let request = gateway.post(CHAT, "alice", streaming("smart"));
            let mut answer = within(request.send()).await.unwrap();
            read_until(&mut answer, "tok0").await;
            (Some(answer), None, chat("smart"))
        } else {
            let call = gateway.spawn(CHAT, "alice", chat("smart"));
            eventually("the engine works", || async { engine.in_flight() == 1 }).await;
            (None, Some(call), streaming("smart"))
        };
        let waiting = [(); 3].map(|()| gateway.spawn(CHAT, "alice", &others));
        gateway.until_waiting(3).await;
        engine.kill_engine();

        // What has begun is the client's, and is not asked for again.
        let (times, outcome) = if let Some(mut answer) = begun {
            read_until(&mut answer, "answer_cut").await;
            (4, Outcome::AnswerCut)
        } else {
            (5, Outcome::Ok)
        };
        for call in whole.into_iter().chain(waiting) {
            let answer = within(call).await.unwrap();
            assert_eq!(answer.status, 200, "{answer:?}");
            assert!(answer.body.contains("tok2"), "{answer:?}");
        }
        assert_eq!(engine.requests().len(), times);
        let records = gateway.records().await;
        let outcomes: Vec<_> = records.iter().map(|record| record.outcome).collect();
        assert_eq!(outcomes, [outcome, Outcome::Ok, Outcome::Ok, Outcome::Ok]);
    }
}

/// A machine switched off by hand looks like this too: the agent is gone, and
/// llama-swap stops. The error is asked for once more when the agent is back,
/// and if it is still there it is the answer.
#[tokio::test]
async fn error_of_a_node_without_its_agent_is_not_believed_at_once() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        load_time: Duration::from_secs(60),
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let agent = gateway.online("node-a", "boot-1").await;
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    eventually("the node works", || async { engine.in_flight() == 1 }).await;
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    engine.kill_engine();
    gateway.until_waiting(1).await;
    assert!(!call.is_finished());

    let _agent = gateway.online("node-a", "boot-1").await;
    eventually("the node works again", || async { engine.in_flight() == 1 }).await;
    engine.kill_engine();
    assert_eq!(within(call).await.unwrap().status, 500);
    assert_eq!(engine.requests().len(), 2);
    assert_eq!(gateway.record().await.outcome, Outcome::UpstreamError(500));
}

/// The node leaves again under a call that has already had its second chance:
/// what the paused engine says is no answer for the client.
#[tokio::test]
async fn second_refusal_of_a_leaving_node_is_a_proper_error() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_secs(10),
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    let control = |what: &str| {
        let url = format!("{}/api/models/{what}", engine.url());
        within(gateway.http.post(url).send())
    };
    for path in [CHAT, MESSAGES] {
        let call = gateway.spawn(path, "alice", chat("smart"));
        for last in [false, true] {
            eventually("the node works", || async { engine.in_flight() == 1 }).await;
            agent.shutting_down().await;
            gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
            control("pause").await.unwrap();
            if !last {
                gateway.until_waiting(1).await;
            }
            eventually("the call has left", || async { engine.in_flight() == 0 }).await;
            control("resume").await.unwrap();
            if last {
                gateway.until_active(0).await;
            }
            agent.send(json!({"type": "shutdown_cancelled"})).await;
            agent.inference(true, &[]).await;
        }
        let answer = within(call).await.unwrap();
        assert_eq!(answer.status, 503);
        assert_eq!(answer.headers["content-type"], "application/json");
        assert!(!answer.headers.contains_key("x-deceneo-node"));
        assert!(!answer.body.contains("llama-swap"), "{answer:?}");
        let error = answer.json()["error"].clone();
        if path == CHAT {
            assert_eq!(error["code"], "node_lost");
        } else {
            assert_eq!(error["type"], "overloaded_error");
        }
    }
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::NodeLost);
    }
}

#[tokio::test]
async fn engine_503_reaches_client() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let pause = http_client().post(format!("{}/api/models/pause", engine.url()));
    within(pause.send()).await.unwrap();

    let answer = Answer::of(gateway.post(CHAT, "alice", chat("smart"))).await;
    assert_eq!(answer.status, 503);
    assert_eq!(answer.json()["error"]["message"], "all inference is paused");
    assert_eq!(engine.requests().len(), 1);
    assert_eq!(gateway.record().await.outcome, Outcome::UpstreamError(503));
}

#[tokio::test]
async fn node_lost_before_first_byte_requeues_once() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(100),
        ..engine_options()
    })
    .await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    // The engine must be ready again before the call is sent once more.
    setup.scheduler.failure_pause = Duration::from_millis(300);
    let gateway = setup.start().await;
    let _agent = gateway.online("node-a", "boot-1").await;

    // Once: served all the same.
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    eventually("the node works", || async { engine.in_flight() == 1 }).await;
    engine.set_ready(false);
    gateway.until_waiting(1).await;
    engine.set_ready(true);
    assert_eq!(within(call).await.unwrap().status, 200);
    assert_eq!(engine.requests().len(), 2);

    // Twice: an error.
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    for count in [3, 4] {
        eventually("the node works", || async {
            engine.requests().len() == count && engine.in_flight() == 1
        })
        .await;
        engine.set_ready(false);
        eventually("the connection is cut", || async {
            engine.in_flight() == 0
        })
        .await;
        engine.set_ready(true);
    }
    let answer = within(call).await.unwrap();
    assert_eq!(answer.status, 503);
    assert_eq!(answer.json()["error"]["code"], "node_lost");
    assert!(!answer.body.contains("127.0.0.1"));
    assert_eq!(engine.requests().len(), 4);

    let records = gateway.records().await;
    let outcomes: Vec<Outcome> = records.iter().map(|call| call.outcome).collect();
    assert_eq!(outcomes, [Outcome::Ok, Outcome::NodeLost]);
}

#[tokio::test]
async fn node_lost_mid_stream_reports_error() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(30),
        tokens: 100,
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    for (path, start) in [
        (CHAT, "data: {\"error\":"),
        (MESSAGES, "event: error\ndata: {"),
    ] {
        let mut response = within(gateway.post(path, "alice", streaming("smart")).send())
            .await
            .unwrap();
        let mut body = read_until(&mut response, "tok1").await;
        engine.set_ready(false);
        while let Some(chunk) = within(response.chunk()).await.unwrap() {
            body.push_str(std::str::from_utf8(&chunk).unwrap());
        }
        engine.set_ready(true);
        let last = body.trim_end().rsplit("\n\n").next().unwrap();
        assert!(last.starts_with(start), "{last}");
        assert!(!body.contains("[DONE]"));
    }
    for record in gateway.records().await {
        assert_eq!(record.outcome, Outcome::NodeLost);
        assert_eq!(record.tokens_out, None);
    }
}

/// When its engine is stopped or dies, llama-swap ends the stream as it ends
/// any other. The client is told what the bytes do not say, whether its
/// stream began with the answer or with the comments of the gateway.
#[tokio::test]
async fn cut_stream_ends_with_an_error() {
    for (path, kind) in [
        (CHAT, "answer_cut"),
        ("/v1/completions", "answer_cut"),
        ("/v1/responses", "answer_cut"),
        (MESSAGES, "api_error"),
    ] {
        for begun_by_gateway in [false, true] {
            let engine = FakeLlamaSwap::start(FakeOptions {
                load_time: Duration::from_millis(if begun_by_gateway { 150 } else { 0 }),
                token_delay: Duration::from_millis(20),
                tokens: 100,
                ..engine_options()
            })
            .await;
            let setup = Setup::new(config(&[("node-a", engine.url())]));
            let setup = if begun_by_gateway {
                hurried(setup)
            } else {
                setup
            };
            let gateway = setup.start().await;
            let _agent = gateway.online("node-a", "boot-1").await;
            let request = gateway.post(path, "alice", streaming("smart"));
            let mut response = within(request.send()).await.unwrap();
            let mut body = read_until(&mut response, "tok1").await;
            if begun_by_gateway {
                engine.kill_engine();
            } else {
                let pause = http_client().post(format!("{}/api/models/pause", engine.url()));
                within(pause.send()).await.unwrap();
            }
            while let Some(chunk) = within(response.chunk()).await.unwrap() {
                body.push_str(std::str::from_utf8(&chunk).unwrap());
            }
            assert_eq!(body.contains(": deceneo "), begun_by_gateway);
            let (_, last) = body.trim_end().rsplit_once("\n\n").unwrap();
            let data = last.strip_prefix("event: error\n").unwrap_or(last);
            assert_eq!(data != last, path == MESSAGES, "{last}");
            let data: Value = serde_json::from_str(&data["data: ".len()..]).unwrap();
            let error = &data["error"];
            let found = if path == MESSAGES { "type" } else { "code" };
            assert_eq!(error[found], kind, "{path}: {last}");

            let record = gateway.record().await;
            assert_eq!(record.outcome.name(), "answer_cut");
            assert_eq!(record.node, Some(node_id("node-a")));
            // What had been said of the counts is kept: only here is it said
            // at the beginning.
            let known = (path == MESSAGES).then_some(PROMPT_TOKENS);
            assert_eq!((record.tokens_in, record.tokens_out), (known, None));
            assert_eq!(engine.requests().len(), 1);
        }
    }
}

const PIECE: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{\"content\":\"a\"},\"finish_reason\":null}]}\n\n";
const LAST_PIECE: &str =
    "data: {\"choices\":[{\"index\":0,\"delta\":{},\"finish_reason\":\"stop\"}]}\n\n";
/// What llama-server says when it is asked to stop.
const LEAVING: &str = "data: {\"error\":{\"code\":503,\"message\":\"server is shutting down\",\"type\":\"unavailable_error\"}}\n\n";
const LEAVING_MESSAGES: &str = "event: error\ndata: {\"code\":503,\"message\":\"server is shutting down\",\"type\":\"unavailable_error\"}\n\n";

fn events(pieces: &[&'static str]) -> Response {
    let pieces: Vec<_> = pieces
        .iter()
        .map(|piece| Ok::<_, Infallible>(*piece))
        .collect();
    let body = Body::from_stream(futures_util::stream::iter(pieces));
    ([("content-type", "text/event-stream")], body).into_response()
}

/// A request that the engine cannot serve, and says so in the stream: the calls
/// behind it do not wait as they do for an engine that has died.
#[tokio::test]
async fn an_error_about_the_request_does_not_set_the_node_aside() {
    const TOO_LONG: &str = "data: {\"error\":{\"code\":400,\"message\":\"too long\",\"type\":\"exceed_context_size_error\"}}\n\n";
    const TOO_LONG_MESSAGES: &str = "event: error\ndata: {\"code\":400,\"message\":\"too long\",\"type\":\"exceed_context_size_error\"}\n\n";
    for (path, error, set_aside) in [
        (CHAT, TOO_LONG, false),
        (MESSAGES, TOO_LONG_MESSAGES, false),
        (CHAT, LEAVING, true),
    ] {
        let engine = ScriptedEngine::start(move |number| match number {
            0 => events(&[PIECE, error]),
            _ => events(&[PIECE, LAST_PIECE]),
        })
        .await;
        let mut setup = Setup::new(config(&[("node-a", engine.url.clone())]));
        setup.scheduler.failure_pause = Duration::from_secs(600);
        let gateway = setup.start().await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let first = Answer::of(gateway.post(path, "alice", streaming("smart"))).await;
        // The client gets what the engine has said, and so does the record.
        assert_eq!(first.body, [PIECE, error].concat());
        let record = gateway.record().await;
        assert_eq!(record.outcome, Outcome::AnswerCut);
        assert_eq!(gateway.node("node-a").await.ready, !set_aside, "{error}");
        if !set_aside {
            let next = Answer::of(gateway.post(path, "alice", streaming("smart"))).await;
            assert_eq!(next.body, [PIECE, LAST_PIECE].concat());
        }
    }
}

/// Not every engine sends the last event, and one that stops may say so
/// itself: the gateway has nothing to add. An answer that ends with an error
/// is not a whole one, whatever comes after it; one that has reached its limit
/// is.
#[tokio::test]
async fn stream_that_says_how_it_ends_is_left_alone() {
    const START: &str =
        "event: message_start\ndata: {\"type\":\"message_start\",\"message\":{}}\n\n";
    const RESPONSES: &str = "/v1/responses";
    const DELTA: &str = "data: {\"type\":\"response.output_text.delta\",\"delta\":\"a\"}\n\n";
    const LIMIT: &str = "data: {\"type\":\"response.incomplete\",\"response\":{}}\n\n";
    const FAILED: &str = "data: {\"type\":\"response.failed\",\"response\":{}}\n\n";
    const DONE: &str = "data: [DONE]\n\n";
    for (path, pieces, outcome) in [
        (CHAT, vec![PIECE, LAST_PIECE], Outcome::Ok),
        (RESPONSES, vec![DELTA, LIMIT], Outcome::Ok),
        (CHAT, vec![PIECE, LEAVING], Outcome::AnswerCut),
        (CHAT, vec![PIECE, LEAVING, DONE], Outcome::AnswerCut),
        (CHAT, vec![LEAVING], Outcome::AnswerCut),
        (MESSAGES, vec![START, LEAVING_MESSAGES], Outcome::AnswerCut),
        (RESPONSES, vec![DELTA, FAILED], Outcome::AnswerCut),
        // An event that nobody has closed, and that says all the same.
        (CHAT, vec!["data: [DONE]"], Outcome::Ok),
        (CHAT, vec!["data: {\"error\":{}}\n"], Outcome::AnswerCut),
    ] {
        let whole = pieces.concat();
        let engine = ScriptedEngine::start(move |_| events(&pieces)).await;
        let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
            .start()
            .await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let answer = Answer::of(gateway.post(path, "alice", streaming("smart"))).await;
        assert_eq!(answer.body, whole);
        assert_eq!(gateway.record().await.outcome, outcome, "{whole}");
    }
}

/// The stream is over and nothing of the answer has reached the client: it
/// need not know. What an engine sends to keep the connection open while it
/// reads a long prompt is not the answer, and half an event is nothing yet.
#[tokio::test]
async fn stream_without_an_answer_is_tried_once_more() {
    const NOTHING: [&[&str]; 5] = [
        &[],
        &[":\n\n"],
        &[": still\n", "\n:", "\n\n"],
        &["data: {\"choices\":"],
        &[":\n\n", "event: message_start\n"],
    ];
    for nothing in NOTHING {
        let engine = ScriptedEngine::start(move |number| match number {
            0 => events(nothing),
            1 => events(&[":\n\n", PIECE, LAST_PIECE]),
            _ => events(nothing),
        })
        .await;
        let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
            .start()
            .await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
        assert_eq!(answer.status, 200);
        assert_eq!(answer.body, [":\n\n", PIECE, LAST_PIECE].concat());
        assert_eq!(engine.received().len(), 2);

        // Twice: an error, and not a third time.
        let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
        assert_eq!(answer.status, 502, "{answer:?}");
        assert_eq!(answer.json()["error"]["code"], "answer_cut");
        assert_eq!(engine.received().len(), 4);
        let outcomes: Vec<_> = gateway.records().await.iter().map(|r| r.outcome).collect();
        assert_eq!(outcomes, [Outcome::Ok, Outcome::AnswerCut]);
    }
}

/// llama-swap takes a moment to notice that an engine has died, and has only
/// errors to give until then. The second chance must not be spent on it, and
/// the agent, which reports the end of that very call, must not hurry it.
#[tokio::test]
async fn second_chance_is_not_spent_on_the_engine_that_has_just_died() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(50),
        notice_time: Duration::from_millis(200),
        ..engine_options()
    })
    .await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    setup.scheduler.failure_pause = Duration::from_millis(400);
    let gateway = setup.start().await;
    let mut agent = gateway.online("node-a", "boot-1").await;
    let call = gateway.spawn(CHAT, "alice", streaming("smart"));
    eventually("the engine works", || async { engine.in_flight() == 1 }).await;
    engine.kill_engine();
    eventually("the call has ended", || async { engine.in_flight() == 0 }).await;
    agent.inference(true, &["gufo/model-a"]).await;
    let answer = within(call).await.unwrap();
    assert_eq!(answer.status, 200, "{answer:?}");
    assert!(answer.body.contains("tok2"), "{answer:?}");
    assert_eq!(engine.requests().len(), 2);
    assert_eq!(gateway.record().await.outcome, Outcome::Ok);
}

/// The same where the client has already been promised a stream.
#[tokio::test]
async fn stream_without_an_answer_becomes_an_error_in_the_one_begun() {
    let engine = ScriptedEngine::start(|_| events(&[":\n\n"])).await;
    let gateway = hurried(Setup::new(config(&[("node-a", engine.url.clone())])))
        .start()
        .await;
    let call = gateway.spawn(CHAT, "alice", streaming("smart"));
    gateway.until_wol(1).await;
    sleep(Duration::from_millis(70)).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let answer = within(call).await.unwrap();
    assert!(answer.complete && !answer.states().is_empty());
    let content = answer.content();
    assert!(content.starts_with("data: {\"error\":"), "{answer:?}");
    assert!(content.contains("answer_cut"));
    assert_eq!(engine.received().len(), 2);
    assert_eq!(gateway.record().await.outcome, Outcome::AnswerCut);
}

/// What llama-swap says in the stream while it loads the model, as v284 writes
/// it.
const LOADING: &str = "data: {\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"llama\"},\"finish_reason\":null}]}\n\n";
/// The same words, from an engine that shows its thoughts.
const THOUGHT: &str = "data: {\"id\":\"x\",\"object\":\"chat.completion.chunk\",\"choices\":[{\"index\":0,\"delta\":{\"reasoning_content\":\"llama\"},\"finish_reason\":null}]}\n\n";
/// The model could not be loaded.
const NOT_LOADED: &str = "data: {\"src\":\"llama-swap\",\"error\":{\"message\":\"upstream command exited prematurely\",\"type\":\"server_error\",\"param\":null,\"code\":\"internal_error\"}}\n\ndata: [DONE]\n\n";

/// They reach the client as they come, and the answer begins after them.
#[tokio::test]
async fn what_llama_swap_says_while_it_loads_is_not_the_first_text() {
    let loaded = Arc::new(Notify::new());
    let wait = Arc::clone(&loaded);
    let engine = ScriptedEngine::start(move |_| {
        let wait = Arc::clone(&wait);
        let answer = futures_util::stream::once(async move {
            wait.notified().await;
            Ok::<_, Infallible>([LOADING, PIECE, LAST_PIECE].concat())
        });
        let (half, rest) = LOADING.split_at(40);
        let start = [LOADING.to_owned() + half, rest.to_owned()].map(Ok);
        let body = Body::from_stream(futures_util::stream::iter(start).chain(answer));
        ([("content-type", "text/event-stream")], body).into_response()
    })
    .await;
    let clock = Arc::new(ManualClock::new(UnixMs(1_800_000_000_000)));
    let mut setup = Setup::new(config(&[("node-a", engine.url.clone())]));
    setup.clock = clock.clone();
    let gateway = setup.start().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let request = gateway.post(CHAT, "alice", streaming("smart"));
    let mut response = within(request.send()).await.unwrap();
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let mut body = String::new();
    while body.matches(LOADING).count() < 2 {
        let chunk = within(response.chunk()).await.unwrap().unwrap();
        body.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    let text_at = UnixMs(1_800_000_007_000);
    clock.set(text_at);
    loaded.notify_one();
    body += &read_until(&mut response, LAST_PIECE).await;
    let content = Answer {
        status: 200,
        headers: response.headers().clone(),
        body,
        complete: true,
    }
    .content();
    let expected = [LOADING, LOADING, LOADING, PIECE, LAST_PIECE].concat();
    assert_eq!(content, expected);
    drop(response);
    let record = gateway.record().await;
    assert_eq!(record.outcome, Outcome::Ok);
    assert_eq!(record.first_byte_at, Some(text_at));
}

/// While its model loads a batch call can be interrupted as before: the client
/// has nothing of the answer yet.
#[tokio::test]
async fn a_call_whose_model_is_loading_can_be_interrupted() {
    let engine = ScriptedEngine::start(|number| match number {
        0 => hanging(Some(LOADING)),
        1 => ([("content-type", "application/json")], "{}").into_response(),
        _ => events(&[PIECE, LAST_PIECE]),
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut batch = within(gateway.post(CHAT, "batch", streaming("smart")).send())
        .await
        .unwrap();
    let mut body = read_until(&mut batch, LOADING).await;
    let interactive = Answer::of(gateway.post(CHAT, "alice", chat("smart"))).await;
    assert_eq!(interactive.body, "{}");
    body += &read_until(&mut batch, LAST_PIECE).await;
    let answer = Answer {
        status: 200,
        headers: batch.headers().clone(),
        body,
        complete: true,
    };
    assert_eq!(answer.content(), [LOADING, PIECE, LAST_PIECE].concat());
    assert_eq!(gateway.records().await[0].preemptions, 1);
}

/// What comes after them is treated as if they had not been there.
#[tokio::test]
async fn a_stream_with_nothing_but_loading_has_not_answered() {
    // The engine has refused the call, and does not say why in numbers.
    const REFUSED: &str = "{\"error\":{\"message\":\"too long\"}}";
    for (first, times, expected, outcome) in [
        // Tried once more, and well.
        (
            vec![LOADING],
            2,
            vec![LOADING, PIECE, LAST_PIECE],
            Outcome::Ok,
        ),
        (
            vec![LOADING, REFUSED],
            2,
            vec![LOADING, PIECE, LAST_PIECE],
            Outcome::Ok,
        ),
        // The reason is for the client.
        (
            vec![LOADING, NOT_LOADED],
            1,
            vec![LOADING, NOT_LOADED],
            Outcome::AnswerCut,
        ),
    ] {
        let script = first.clone();
        let engine = ScriptedEngine::start(move |number| match number {
            0 => events(&script),
            _ => events(&[PIECE, LAST_PIECE]),
        })
        .await;
        let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
            .start()
            .await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
        assert!(answer.complete);
        assert_eq!(answer.content(), expected.concat());
        assert_eq!(engine.received().len(), times, "{first:?}");
        assert_eq!(gateway.record().await.outcome, outcome);
    }
}

/// The model is loaded and the engine refuses the request, too late for a
/// status: llama-swap passes the bare words on, which no client can read there.
/// The next attempt would go no better, and the engine is well.
#[tokio::test]
async fn a_request_refused_on_a_cold_start_is_not_repeated() {
    let of_llama =
        |code: u16| format!("{{\"error\":{{\"code\":{code},\"message\":\"too long\"}}}}\n");
    let at_the_top = "{\"object\":\"error\",\"message\":\"too long\",\"code\":422}".to_owned();
    let of_the_gateway = "The node refuses the key of the gateway.";
    for (body, status, message) in [
        (of_llama(400), 400, "too long"),
        (at_the_top, 422, "too long"),
        // The key is the gateway's: the client must not look at its own.
        (of_llama(401), 401, of_the_gateway),
        (of_llama(403), 403, of_the_gateway),
    ] {
        let body: &str = body.leak();
        let (half, rest) = body.split_at(20);
        let engine = ScriptedEngine::start(move |number| match number {
            0 => events(&[LOADING, half, rest]),
            _ => events(&[PIECE, LAST_PIECE]),
        })
        .await;
        let mut setup = Setup::new(config(&[("node-a", engine.url.clone())]));
        setup.scheduler.failure_pause = Duration::from_secs(600);
        let gateway = setup.start().await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let call = gateway.spawn(CHAT, "alice", streaming("smart"));
        let answer = within(call).await.unwrap();
        assert_eq!((answer.status, answer.complete), (200, true));
        let content = answer.content();
        let event = content.strip_prefix(LOADING).unwrap();
        let data = event.strip_prefix("data: ").unwrap();
        let error = &serde_json::from_str::<Value>(data).unwrap()["error"];
        assert_eq!(error["code"], "engine_error", "{content}");
        assert!(error["message"].as_str().unwrap().starts_with(message));
        assert_eq!(engine.received().len(), 1, "{body}");
        let outcome = gateway.record().await.outcome;
        assert_eq!(outcome, Outcome::UpstreamError(status));
        // The node goes on.
        assert!(gateway.node("node-a").await.ready);
        let next = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
        assert_eq!(next.body, [PIECE, LAST_PIECE].concat());
    }

    // These speak of the engine, and the next attempt may go well. Where no
    // stream has begun a refusal has a status, or it is no answer at all.
    let of_the_engine = [408, 425, 429, 500, 503].map(|code| (LOADING, code));
    for (said, code) in of_the_engine.into_iter().chain([("", 400)]) {
        let body: &str = of_llama(code).leak();
        let engine = ScriptedEngine::start(move |number| match number {
            0 => events(&[said, body]),
            _ => events(&[PIECE, LAST_PIECE]),
        })
        .await;
        let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
            .start()
            .await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
        assert_eq!(answer.content(), [said, PIECE, LAST_PIECE].concat());
        assert_eq!(engine.received().len(), 2, "{code}");
    }
}

/// Whatever may have been said by the engine is text of the answer: the call is
/// not repeated, and the client hears that it was cut.
#[tokio::test]
async fn thoughts_of_the_engine_are_text() {
    let engine = ScriptedEngine::start(|_| events(&[LOADING, THOUGHT])).await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let answer = Answer::of(gateway.post(CHAT, "alice", streaming("smart"))).await;
    let content = answer.content();
    let error = content.strip_prefix(&[LOADING, THOUGHT].concat());
    assert!(error.unwrap().contains("answer_cut"), "{content}");
    assert_eq!(engine.received().len(), 1);
    let record = gateway.record().await;
    assert_eq!(record.outcome, Outcome::AnswerCut);
    assert!(record.first_byte_at.is_some());
}

/// llama-server sends its headers before it has read the prompt. Stopped in
/// that moment it refuses the call in the stream, where there is no status any
/// more. The network may bring the refusal in pieces.
#[tokio::test]
async fn refusal_in_the_stream_of_a_leaving_node_is_requeued() {
    for (path, refusal, cut) in [
        (CHAT, LEAVING, 0),
        (CHAT, LEAVING, 3),
        (CHAT, LEAVING, 40),
        (CHAT, LEAVING, LEAVING.len() - 1),
        (MESSAGES, LEAVING_MESSAGES, 0),
        (MESSAGES, LEAVING_MESSAGES, "event: error\n".len()),
        (MESSAGES, LEAVING_MESSAGES, 40),
    ] {
        let (beginning, rest) = refusal.split_at(cut);
        for leaving in [true, false] {
            let stopped = Arc::new(Notify::new());
            let stop = Arc::clone(&stopped);
            let engine = ScriptedEngine::start(move |number| {
                if number > 0 {
                    return events(&[PIECE, LAST_PIECE]);
                }
                let stopped = Arc::clone(&stopped);
                let refusal = futures_util::stream::once(async move {
                    stopped.notified().await;
                    Ok::<_, Infallible>(beginning)
                });
                let rest = futures_util::stream::once(async move {
                    sleep(Duration::from_millis(20)).await;
                    Ok(rest)
                });
                let start = futures_util::stream::iter([Ok(":\n\n")]);
                let body = Body::from_stream(start.chain(refusal).chain(rest));
                ([("content-type", "text/event-stream")], body).into_response()
            })
            .await;
            let nodes = config(&[("node-a", engine.url.clone())]);
            let gateway = Setup::new(nodes).start().await;
            let mut agent = gateway.online("node-a", "boot-1").await;
            let call = gateway.spawn(path, "alice", streaming("smart"));
            eventually("sent", || async { engine.received().len() == 1 }).await;
            if leaving {
                agent.shutting_down().await;
                gateway.until_phase("node-a", NodePhase::ShuttingDown).await;
            }
            stop.notify_one();
            let expected = if leaving {
                gateway.until_waiting(1).await;
                assert!(!call.is_finished());
                agent.send(json!({"type": "shutdown_cancelled"})).await;
                agent.inference(true, &[]).await;
                [PIECE, LAST_PIECE].concat()
            } else {
                // The engine's own answer, for what it is worth.
                [":\n\n", refusal].concat()
            };
            assert_eq!(within(call).await.unwrap().body, expected);
            let (times, outcome) = if leaving {
                (2, Outcome::Ok)
            } else {
                (1, Outcome::AnswerCut)
            };
            assert_eq!(engine.received().len(), times);
            assert_eq!(gateway.record().await.outcome, outcome);
        }
    }
}

/// The beginning of an answer is not held back for ever, whatever it is.
#[tokio::test]
async fn first_event_that_never_ends_is_passed_on() {
    let long: &str = format!("data: {}", "x".repeat(64 * 1024)).leak();
    let engine = ScriptedEngine::start(move |_| hanging(Some(long))).await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut response = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    assert_eq!(read_until(&mut response, &long[6..]).await, long);
}

/// An answer that breaks off in the middle of an event: the error must be an
/// event of its own.
#[tokio::test]
async fn error_after_half_an_event_is_readable() {
    let engine = ScriptedEngine::start(|_| hanging(Some("data: {}\n\ndata: {\"half\":"))).await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let mut response = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    let mut body = read_until(&mut response, "half").await;
    let _agent = gateway.online("node-a", "boot-2").await;
    body += &read_until(&mut response, "node_lost").await;
    let error = body.split("\n\n").nth(2).unwrap();
    assert!(error.starts_with("data: {\"error\":"), "{body}");
}

/// Where there is no way to say it, the connection breaks: half an answer
/// must not look like a whole one.
#[tokio::test]
async fn half_of_a_whole_answer_breaks_the_connection() {
    let engine = ScriptedEngine::start(|_| {
        let mut response = hanging(Some("{\"half\":"));
        let json = "application/json".parse().unwrap();
        response.headers_mut().insert("content-type", json);
        response
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url.clone())]))
        .start()
        .await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let call = gateway.spawn(CHAT, "alice", chat("smart"));
    eventually("the call is on the node", || async {
        engine.received().len() == 1
    })
    .await;
    // Time for the first bytes to come back.
    sleep(Duration::from_millis(30)).await;
    let _agent = gateway.online("node-a", "boot-2").await;
    let answer = within(call).await.unwrap();
    assert_eq!(answer.status, 200);
    assert_eq!(
        (answer.body.as_str(), answer.complete),
        ("{\"half\":", false)
    );
    assert_eq!(gateway.record().await.outcome, Outcome::NodeLost);
}

/// A machine that lost power leaves its connections open. They end when the
/// gateway learns that the machine is down, or has started again.
#[tokio::test]
async fn node_back_with_new_boot_ends_hung_calls() {
    let engine = ScriptedEngine::start(|number| match number {
        0 => hanging(Some("data: {\"n\":1}\n\n")),
        1 => hanging(None),
        _ => "data: [DONE]\n\n".into_response(),
    })
    .await;
    let mut config = config(&[("node-a", engine.url.clone())]);
    config["models"][0]["slots"] = json!(2);
    let gateway = Setup::new(config).start().await;
    let agent = gateway.online("node-a", "boot-1").await;
    let mut begun = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    read_until(&mut begun, "\"n\"").await;
    let silent = gateway.spawn(CHAT, "alice", streaming("smart"));
    eventually("both are on the node", || async {
        engine.received().len() == 2
    })
    .await;

    // The connection is lost: nothing happens to the calls yet.
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    assert_eq!(gateway.scheduler.snapshot().await.active.len(), 2);

    let _agent = gateway.online("node-a", "boot-2").await;
    let rest = read_until(&mut begun, "}}\n\n").await;
    assert!(rest.contains("node_lost"), "{rest}");
    assert!(within(begun.chunk()).await.unwrap().is_none());
    let silent = within(silent).await.unwrap();
    assert_eq!(
        (silent.status, silent.body.as_str()),
        (200, "data: [DONE]\n\n")
    );
    let records = gateway.records().await;
    let outcomes: Vec<Outcome> = records.iter().map(|call| call.outcome).collect();
    assert_eq!(outcomes, [Outcome::NodeLost, Outcome::Ok]);
}

#[tokio::test]
async fn agent_link_loss_does_not_cut_a_running_stream() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(50),
        tokens: 6,
        ..engine_options()
    })
    .await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let agent = gateway.online("node-a", "boot-1").await;
    let call = gateway.spawn(CHAT, "alice", streaming("smart"));
    eventually("the node works", || async { engine.in_flight() == 1 }).await;
    drop(agent);
    gateway.until_phase("node-a", NodePhase::Unreachable).await;
    // The agent has restarted; the machine has not.
    let _agent = gateway.online("node-a", "boot-1").await;
    assert!(!call.is_finished());

    let answer = within(call).await.unwrap();
    let expected = direct(&engine, CHAT, streaming("gufo/model-a")).await;
    assert_eq!(answer.body, expected.body);
    assert_eq!(engine.cancelled(), 0);
    assert_eq!(gateway.record().await.outcome, Outcome::Ok);
}

#[tokio::test]
async fn models_list_shows_aliases_allowed_for_client() {
    let engine = engine().await;
    let gateway = Setup::new(config(&[("node-a", engine.url())]))
        .start()
        .await;
    let list = |client: &'static str| {
        let request = gateway
            .http
            .get(format!("{}/v1/models", gateway.url))
            .header("x-api-key", format!("key-{client}"));
        Answer::of(request)
    };
    for (client, expected) in [
        (
            "alice",
            vec!["model-a", "model-b", "small", "smart", "smart-fast"],
        ),
        ("dora", vec!["model-b", "small"]),
    ] {
        let answer = list(client).await;
        assert_eq!(answer.status, 200);
        let answer = answer.json();
        assert_eq!(answer["object"], "list");
        let models = answer["data"].as_array().unwrap();
        assert!(models.iter().all(|model| model["object"] == "model"));
        let ids: Vec<&str> = models.iter().map(|m| m["id"].as_str().unwrap()).collect();
        assert_eq!(ids, expected, "{client}");
    }
    assert_eq!(list("carl").await.status, 401);
    // Nobody was asked and nobody was woken.
    assert_eq!(gateway.wake.count(), 0);
    assert_eq!(gateway.store.recent_calls(10).await.unwrap(), []);
}

#[tokio::test]
async fn buffered_bytes_limit_is_429_and_is_released() {
    let engine = engine().await;
    let mut setup = Setup::new(config(&[("node-a", engine.url())]));
    setup.api.max_buffered_bytes = 1000;
    let gateway = setup.start().await;
    let body = json!({"model": "smart", "x": "y".repeat(600)});
    // The first one waits for the node with its body in memory.
    let first = gateway.spawn(CHAT, "alice", &body);
    gateway.until_waiting(1).await;

    for path in [CHAT, MESSAGES] {
        let refused = Answer::of(gateway.post(path, "alice", &body)).await;
        assert_eq!(refused.status, 429);
        assert!(refused.headers.contains_key("retry-after"));
        assert!(refused.body.contains("rate_limit_error"), "{refused:?}");
    }
    // A small one still fits.
    let small = gateway.spawn(CHAT, "alice", chat("smart"));
    gateway.until_waiting(2).await;
    let _agent = gateway.online("node-a", "boot-1").await;
    assert_eq!(within(first).await.unwrap().status, 200);
    assert_eq!(within(small).await.unwrap().status, 200);

    // Everything was given back, whatever became of the calls.
    for _ in 0..3 {
        let answer = Answer::of(gateway.post(CHAT, "alice", &body)).await;
        assert_eq!(answer.status, 200);
        let refused = Answer::of(gateway.post(CHAT, "alice", "z".repeat(900))).await;
        assert_eq!(refused.status, 400);
    }
}

/// A node never sees the key of another.
#[tokio::test]
async fn each_node_gets_its_own_key() {
    let ok = |_| "{}".into_response();
    let engines = [
        ScriptedEngine::start(ok).await,
        ScriptedEngine::start(ok).await,
        ScriptedEngine::start(ok).await,
    ];
    let mut nodes = config(&[
        ("node-a", engines[0].url.clone()),
        ("node-b", engines[1].url.clone()),
        ("node-c", engines[2].url.clone()),
    ]);
    nodes["models"] = json!([{"id": "model-a"}, {"id": "model-b"}, {"id": "model-c"}]);
    for (index, model) in ["model-a", "model-b", "model-c"].iter().enumerate() {
        nodes["nodes"][index]["models"] = json!([model]);
    }
    let mut setup = Setup::new(nodes);
    setup.node_keys = node_keys(&[("node-a", "secret-a"), ("node-b", "secret-b")]);
    let gateway = setup.start().await;
    let _a = gateway.online("node-a", "boot-1").await;
    let _b = gateway.online("node-b", "boot-1").await;
    let _c = gateway.online("node-c", "boot-1").await;
    for (index, (model, key)) in [
        ("model-a", Some("Bearer secret-a")),
        ("model-b", Some("Bearer secret-b")),
        ("model-c", None),
    ]
    .into_iter()
    .enumerate()
    {
        let answer = Answer::of(gateway.post(CHAT, "alice", chat(model))).await;
        assert_eq!(answer.status, 200, "{model}: {}", answer.body);
        let received = &engines[index].received()[0];
        let sent = received.headers.get("authorization");
        assert_eq!(sent.map(|value| value.to_str().unwrap()), key, "{model}");
    }
}

#[tokio::test]
async fn client_credentials_never_reach_the_node() {
    let engine = ScriptedEngine::start(|_| {
        let headers = [
            ("x-deceneo-node", "forged"),
            ("connection", "x-hop"),
            ("x-hop", "1"),
            ("x-engine", "kept"),
        ];
        (headers, "{}").into_response()
    })
    .await;
    let mut setup = Setup::new(config(&[("node-a", engine.url.clone())]));
    setup.node_keys = node_keys(&[("node-a", "node-secret")]);
    let gateway = setup.start().await;
    let _agent = gateway.online("node-a", "boot-1").await;
    let request = gateway
        .post("/v1/messages?beta=true", "alice", chat("smart"))
        .header("x-api-key", "key-alice")
        .header("api-key", "key-alice")
        .header("cookie", "session=key-alice")
        .header("proxy-authorization", "Basic key-alice")
        .header("x-deceneo-session", "key-alice")
        .header("connection", "keep-alive, x-private")
        .header("x-private", "key-alice")
        .header("te", "trailers")
        .header("accept-encoding", "gzip")
        .header("anthropic-version", "2023-06-01")
        .header("origin", "https://key-alice")
        .header("sec-fetch-site", "cross-site")
        .header("sec-fetch-mode", "cors")
        .header("accept", "text/event-stream")
        .header("accept", "application/json")
        .header("user-agent", "test");
    let answer = Answer::of(request).await;
    assert_eq!(answer.status, 200);
    assert_eq!(answer.headers["x-deceneo-node"], "node-a");
    assert_eq!(answer.headers["x-engine"], "kept");
    assert!(!answer.headers.contains_key("x-hop"));

    let received = &engine.received()[0];
    assert_eq!(received.uri.to_string(), "/v1/messages?beta=true");
    let headers = &received.headers;
    assert_eq!(headers["authorization"], "Bearer node-secret");
    assert_eq!(headers["accept-encoding"], "identity");
    assert_eq!(headers["anthropic-version"], "2023-06-01");
    assert_eq!(headers["user-agent"], "test");
    assert_eq!(headers["content-type"], "application/json");
    assert_eq!(
        headers["content-length"],
        received.body.len().to_string().as_str()
    );
    for (name, value) in headers {
        let value = value.to_str().unwrap();
        assert!(!value.contains("key-alice"), "{name}: {value}");
        assert!(!name.as_str().starts_with("x-deceneo-"), "{name}");
        // The page in a browser that calls the gateway does not call the node.
        assert!(!name.as_str().starts_with("sec-fetch-"), "{name}");
    }
    assert_eq!(headers.get_all("accept").iter().count(), 2);
}

/// The node has seen the gateway's key and no other. Its 401 passed on, the
/// client would look for the fault in its own.
#[tokio::test]
async fn a_node_that_refuses_the_gateway_is_not_the_clients_fault() {
    for status in [StatusCode::UNAUTHORIZED, StatusCode::FORBIDDEN] {
        let engine = ScriptedEngine::start(move |_| {
            let headers = [("www-authenticate", "Basic realm=\"llama-swap\"")];
            (status, headers, "unauthorized: invalid API key").into_response()
        })
        .await;
        let gateway = hurried(Setup::new(config(&[("node-a", engine.url.clone())])))
            .start()
            .await;
        // After its stream has started, then before.
        let begun = gateway.spawn(CHAT, "alice", streaming("smart"));
        gateway.until_wol(1).await;
        sleep(Duration::from_millis(70)).await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let begun = within(begun).await.unwrap();
        assert_eq!((begun.status, begun.complete), (200, true));
        let event = begun.content();
        let event = serde_json::from_str(event.strip_prefix("data: ").unwrap()).unwrap();
        let mut errors: Vec<Value> = vec![event];
        for body in [chat("smart"), streaming("smart")] {
            let answer = Answer::of(gateway.post(CHAT, "alice", body)).await;
            assert_eq!(answer.status, 502);
            assert!(!answer.headers.contains_key("www-authenticate"));
            errors.push(answer.json());
        }
        for error in errors {
            assert_eq!(error["error"]["code"], "engine_error");
            assert_eq!(error["error"]["type"], "server_error");
            let message = error["error"]["message"].as_str().unwrap();
            assert!(message.contains("key of the gateway"), "{message}");
        }
        let anthropic = Answer::of(gateway.post(MESSAGES, "alice", chat("smart"))).await;
        assert_eq!(anthropic.status, 502);
        assert_eq!(anthropic.json()["error"]["type"], "api_error");
        let records = gateway.records().await;
        assert_eq!(records.len(), 4);
        for record in records {
            assert_eq!(record.outcome, Outcome::UpstreamError(status.as_u16()));
        }
        // It answers, and is not set aside.
        assert!(gateway.node("node-a").await.ready);
    }
}

#[tokio::test]
async fn every_accepted_call_has_a_final_outcome() {
    // Every other answer hangs.
    let engine = ScriptedEngine::start(|number| match number {
        0 => "{\"usage\":{\"prompt_tokens\":1}}".into_response(),
        1 => StatusCode::IM_A_TEAPOT.into_response(),
        2 => hanging(Some("data: {}\n\n")),
        3 => hanging(None),
        4 => hanging(Some("data: {\"lost\":1}\n\n")),
        _ => Response::default(),
    })
    .await;
    let mut configuration = config(&[("node-a", engine.url.clone())]);
    configuration["policy"] = json!({"system": {"max_wait_s": 1}});
    let gateway = Setup::new(configuration.clone()).start().await;

    // Expired; nobody wakes a node for it.
    let expired = gateway.spawn(CHAT, "system", chat("small"));
    gateway.until_waiting(1).await;
    // Gone from the queue.
    let gone = gateway.spawn(CHAT, "agent", chat("small"));
    gateway.until_waiting(2).await;
    gone.abort();
    gateway.until_waiting(1).await;
    assert_eq!(within(expired).await.unwrap().status, 504);

    let agent = gateway.online("node-a", "boot-1").await;
    let ok = Answer::of(gateway.post(CHAT, "alice", chat("smart"))).await;
    assert_eq!(ok.status, 200);
    let refused = Answer::of(gateway.post(CHAT, "alice", chat("smart"))).await;
    assert_eq!(refused.status, 418);
    // Gone with half an answer, and with none.
    for text in ["data: {}", ""] {
        let call = gateway.post(CHAT, "alice", streaming("smart"));
        let sent = engine.received().len();
        let reader = tokio::spawn(async move {
            let mut response = call.send().await.unwrap();
            read_until(&mut response, text).await;
            if text.is_empty() {
                let _ = response.chunk().await;
            }
        });
        eventually("sent", || async { engine.received().len() > sent }).await;
        if text.is_empty() {
            reader.abort();
        } else {
            within(reader).await.unwrap();
        }
        gateway.until_active(0).await;
    }
    // The node is lost in the middle.
    let mut lost = within(gateway.post(CHAT, "alice", streaming("smart")).send())
        .await
        .unwrap();
    read_until(&mut lost, "lost").await;
    drop(agent);
    let _agent = gateway.online("node-a", "boot-2").await;
    read_until(&mut lost, "node_lost").await;
    // No node has the model any more.
    configuration["nodes"][0]["models"] = json!(["model-a"]);
    gateway.replace_config(configuration).await;
    let unservable = Answer::of(gateway.post(CHAT, "alice", chat("small"))).await;
    assert_eq!(unservable.status, 503);
    assert_eq!(unservable.json()["error"]["code"], "no_node_available");
    // The caller gives up before it is told that the call was accepted.
    let submit = gateway
        .scheduler
        .submit(request("alice", TrafficClass::Interactive, "model-a"));
    let mut submit = Box::pin(submit);
    let _ = futures_util::poll!(&mut submit);
    drop(submit);

    let outcomes = || async {
        let records = gateway.records().await;
        assert!(records.iter().all(|call| call.finished_at.is_some()));
        records
            .iter()
            .map(|call| call.outcome)
            .collect::<Vec<Outcome>>()
    };
    eventually("the last row", || async { outcomes().await.len() == 9 }).await;
    assert_eq!(
        outcomes().await,
        [
            Outcome::Expired,
            Outcome::ClientGone,
            Outcome::Ok,
            Outcome::UpstreamError(418),
            Outcome::ClientGone,
            Outcome::ClientGone,
            Outcome::NodeLost,
            Outcome::Unservable,
            Outcome::ClientGone,
        ]
    );
    let snapshot = gateway.scheduler.snapshot().await;
    assert_eq!((snapshot.waiting, snapshot.active), (vec![], vec![]));
}

/// What the node calls the model is looked up when the call is sent, not
/// when it arrives.
/// A key that is taken away is not good for the calls that are waiting either,
/// which could be served hours later. They get what a new one gets.
#[tokio::test]
async fn calls_that_wait_with_a_key_taken_away_get_a_401() {
    let engine = engine().await;
    let before = config(&[("node-a", engine.url())]);
    let change = |id: &str, change: &dyn Fn(&mut Vec<Value>, usize)| {
        let mut config = before.clone();
        let clients = config["clients"].as_array_mut().unwrap();
        let index = clients.iter().position(|client| client["id"] == id);
        change(clients, index.unwrap());
        config
    };
    for (case, client, changed) in [
        (
            "disabled",
            "alice",
            change("alice", &|clients, index| {
                clients[index]["enabled"] = json!(false);
            }),
        ),
        (
            "removed",
            "batch",
            change("batch", &|clients, index| {
                clients.remove(index);
            }),
        ),
        (
            "another key",
            "agent",
            change("agent", &|clients, index| {
                clients[index]["key_sha256"] = json!(sha256_hex("another"));
            }),
        ),
    ] {
        let gateway = hurried(Setup::new(before.clone())).start().await;
        let whole = gateway.spawn(CHAT, client, chat("smart"));
        let anthropic = gateway.spawn(MESSAGES, client, chat("smart"));
        let begun = gateway.spawn(CHAT, client, streaming("smart"));
        let other = gateway.spawn(CHAT, "dora", chat("small"));
        gateway.until_waiting(4).await;
        sleep(Duration::from_millis(70)).await;
        gateway.replace_config(changed).await;

        let new = Answer::of(gateway.post(CHAT, client, chat("smart"))).await;
        assert_eq!(new.status, 401, "{case}");
        let whole = within(whole).await.unwrap();
        assert_eq!((whole.status, &whole.body), (401, &new.body), "{case}");
        for header in ["www-authenticate", "content-type"] {
            assert_eq!(whole.headers[header], new.headers[header], "{case}");
        }
        let anthropic = within(anthropic).await.unwrap();
        assert_eq!(anthropic.status, 401, "{case}");
        assert_eq!(anthropic.json()["error"]["type"], "authentication_error");
        let begun = within(begun).await.unwrap();
        assert_eq!((begun.status, begun.complete), (200, true), "{case}");
        let event = begun.content();
        let event: Value = serde_json::from_str(event.strip_prefix("data: ").unwrap()).unwrap();
        assert_eq!(event, new.json(), "{case}");

        // Nobody else has noticed.
        let _agent = gateway.online("node-a", "boot-1").await;
        assert_eq!(within(other).await.unwrap().status, 200, "{case}");
        let records = gateway.records().await;
        let outcomes: Vec<Outcome> = records.iter().map(|call| call.outcome).collect();
        let refused = Outcome::Unservable;
        assert_eq!(
            outcomes
                .iter()
                .filter(|&&outcome| outcome == refused)
                .count(),
            3
        );
        assert_eq!(outcomes.len(), 4);
    }
    // None of theirs has got there.
    assert_eq!(engine.requests().len(), 3);
}

/// It is on its node, and goes on to its end. If it has to be sent again, it
/// would be a new call.
#[tokio::test]
async fn a_running_call_with_a_key_taken_away_goes_on() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        token_delay: Duration::from_millis(100),
        ..engine_options()
    })
    .await;
    let before = config(&[("node-a", engine.url())]);
    let mut after = before.clone();
    after["clients"][0]["enabled"] = json!(false);
    for (cut, status) in [(false, 200), (true, 401)] {
        let gateway = Setup::new(before.clone()).start().await;
        let _agent = gateway.online("node-a", "boot-1").await;
        let call = gateway.spawn(CHAT, "alice", chat("smart"));
        eventually("the node works", || async { engine.in_flight() == 1 }).await;
        gateway.replace_config(after.clone()).await;
        if cut {
            engine.set_ready(false);
        }
        assert_eq!(within(call).await.unwrap().status, status);
        engine.set_ready(true);
    }
    assert_eq!(engine.requests().len(), 2);
}

/// The configuration changes while the body of the call is arriving.
#[tokio::test]
async fn a_key_taken_away_while_the_call_arrives_is_refused() {
    let before = config(&[("node-a", "http://127.0.0.1:1".to_owned())]);
    let gateway = Setup::new(before.clone()).start().await;
    let (send, body) = tokio::sync::mpsc::channel::<Result<String, std::io::Error>>(1);
    let body = reqwest::Body::wrap_stream(futures_util::stream::unfold(body, |mut body| async {
        Some((body.recv().await?, body))
    }));
    let request = gateway.post(CHAT, "alice", "").body(body);
    let call = tokio::spawn(Answer::of(request));
    let text = chat("smart").to_string();
    let (first, second) = text.split_at(5);
    send.send(Ok(first.to_owned())).await.unwrap();
    // Time for the key to be looked at.
    sleep(Duration::from_millis(100)).await;
    let mut after = before;
    after["clients"][0]["enabled"] = json!(false);
    gateway.replace_config(after).await;
    send.send(Ok(second.to_owned())).await.unwrap();
    drop(send);
    assert_eq!(within(call).await.unwrap().status, 401);
    assert_eq!(gateway.records().await.len(), 0);
}

#[tokio::test]
async fn config_replaced_while_calls_wait() {
    let engine = FakeLlamaSwap::start(FakeOptions {
        models: vec!["new/name".to_owned()],
        tokens: 1,
        ..FakeOptions::default()
    })
    .await;
    let old = config(&[("node-a", "http://127.0.0.1:1".to_owned())]);
    let gateway = Setup::new(old.clone()).start().await;
    let renamed = gateway.spawn(CHAT, "alice", chat("smart"));
    let removed = gateway.spawn(CHAT, "alice", chat("small"));
    gateway.until_waiting(2).await;

    let mut new = config(&[("node-a", engine.url())]);
    new["models"] = json!([{"id": "model-a", "upstream": "new/name"}]);
    new["nodes"][0]["models"] = json!(["model-a"]);
    new["aliases"] = json!({"smart": {"model": "model-a"}});
    new["clients"].as_array_mut().unwrap().truncate(1);
    let mut broken = new.clone();
    broken["models"][0]["slots"] = json!(0);
    let broken = serde_json::from_value(broken).unwrap();
    assert!(gateway.scheduler.replace_config(broken).await.is_err());
    assert_eq!(gateway.scheduler.snapshot().await.waiting.len(), 2);

    gateway.replace_config(new).await;
    let removed = within(removed).await.unwrap();
    assert_eq!(removed.status, 503);
    let _agent = gateway.online("node-a", "boot-1").await;
    assert_eq!(within(renamed).await.unwrap().status, 200);
    assert_eq!(engine.requests()[0].model, "new/name");
    // Whoever calls now is judged by the new configuration.
    let answer = Answer::of(gateway.post(CHAT, "dora", chat("smart"))).await;
    assert_eq!(answer.status, 401);
}
