#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The fake llama-swap seen from outside: plain HTTP over a real socket.
//! Waits are on conditions with a timeout, never fixed sleeps, and no test
//! waits more than `WAIT` for anything.

use std::collections::BTreeMap;
use std::future::Future;
use std::pin::Pin;
use std::time::{Duration, Instant};

use bytes::Bytes;
use deceneo_sim::{FakeLlamaSwap, FakeOptions, PROMPT_TOKENS, RecordedRequest, trusting};
use futures_util::{Stream, StreamExt};
use serde_json::{Value, json};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpStream;
use tokio::time::timeout;

const WAIT: Duration = Duration::from_millis(1500);

fn options(models: &[&str], tokens: usize) -> FakeOptions {
    FakeOptions {
        models: models.iter().map(|m| m.to_string()).collect(),
        aliases: BTreeMap::new(),
        api_key: None,
        load_time: Duration::ZERO,
        notice_time: Duration::ZERO,
        token_delay: Duration::ZERO,
        tokens,
        reply_text: None,
    }
}

fn client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .timeout(WAIT)
        .tls_backend_preconfigured(trusting(&[]))
        .build()
        .unwrap()
}

async fn get(sim: &FakeLlamaSwap, path: &str) -> reqwest::Response {
    client()
        .get(format!("{}{path}", sim.url()))
        .send()
        .await
        .unwrap()
}

async fn post(sim: &FakeLlamaSwap, path: &str, body: &str) -> reqwest::Response {
    client()
        .post(format!("{}{path}", sim.url()))
        .header("content-type", "application/json")
        .body(body.to_string())
        .send()
        .await
        .unwrap()
}

async fn json_of(response: reqwest::Response) -> Value {
    serde_json::from_str(&response.text().await.unwrap()).unwrap()
}

/// A request body for `model`, as an OpenAI or Anthropic client would send it.
fn body(model: &str, stream: bool) -> String {
    format!(
        r#"{{"model":"{model}","stream":{stream},"messages":[{{"role":"user","content":"hi"}}]}}"#
    )
}

async fn running(sim: &FakeLlamaSwap) -> Value {
    json_of(get(sim, "/running").await).await
}

fn running_is(value: &Value, model: &str, state: &str) -> bool {
    *value == json!({"running": [{"model": model, "state": state}]})
}

/// Polls `cond` every few milliseconds until it holds or `WAIT` has passed.
async fn eventually<F, Fut>(what: &str, mut cond: F)
where
    F: FnMut() -> Fut,
    Fut: Future<Output = bool>,
{
    let deadline = Instant::now() + WAIT;
    while !cond().await {
        assert!(Instant::now() < deadline, "timed out waiting for {what}");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// --- reading an SSE response ---------------------------------------------

#[derive(Debug, PartialEq)]
enum End {
    /// The server finished the response.
    Complete,
    /// The connection broke before the response was complete.
    Broken,
}

struct Blocks {
    inner: Pin<Box<dyn Stream<Item = reqwest::Result<Bytes>> + Send>>,
    pending: String,
}

impl Blocks {
    fn new(response: reqwest::Response) -> Self {
        Self {
            inner: Box::pin(response.bytes_stream()),
            pending: String::new(),
        }
    }

    /// The next block (text up to a blank line), or how the response ended.
    async fn next(&mut self) -> Result<String, End> {
        loop {
            if let Some(end) = self.pending.find("\n\n") {
                let block = self.pending[..end].to_string();
                self.pending.drain(..end + 2);
                return Ok(block);
            }
            let item = timeout(WAIT, self.inner.next())
                .await
                .expect("timed out waiting for stream data");
            match item {
                Some(Ok(chunk)) => self.pending.push_str(&String::from_utf8_lossy(&chunk)),
                Some(Err(_)) => return Err(End::Broken),
                None => return Err(End::Complete),
            }
        }
    }

    async fn all(mut self) -> (Vec<String>, End) {
        let mut blocks = Vec::new();
        loop {
            match self.next().await {
                Ok(block) => blocks.push(block),
                Err(end) => return (blocks, end),
            }
        }
    }
}

/// The JSON after `data: ` in a block.
fn data(block: &str) -> Value {
    let line = block
        .lines()
        .find_map(|line| line.strip_prefix("data: "))
        .unwrap_or_else(|| panic!("no data line in {block:?}"));
    serde_json::from_str(line).unwrap_or_else(|e| panic!("{e}: {line:?}"))
}

fn event_name(block: &str) -> &str {
    block
        .lines()
        .find_map(|line| line.strip_prefix("event: "))
        .unwrap_or_else(|| panic!("no event line in {block:?}"))
}

// --- raw sockets -----------------------------------------------------------

fn address(sim: &FakeLlamaSwap) -> String {
    sim.url().strip_prefix("http://").unwrap().to_string()
}

async fn raw_post(sim: &FakeLlamaSwap, path: &str, body: &str) -> TcpStream {
    let mut stream = TcpStream::connect(address(sim)).await.unwrap();
    let request = format!(
        "POST {path} HTTP/1.1\r\nHost: sim\r\nContent-Type: application/json\r\n\
         Content-Length: {}\r\n\r\n{body}",
        body.len()
    );
    stream.write_all(request.as_bytes()).await.unwrap();
    stream
}

/// Reads until what has arrived contains `needle`, and returns all of it.
async fn read_until(stream: &mut TcpStream, needle: &str) -> String {
    let mut seen = Vec::new();
    let mut buf = [0u8; 4096];
    loop {
        let n = timeout(WAIT, stream.read(&mut buf))
            .await
            .unwrap_or_else(|_| panic!("timed out waiting for {needle:?}"))
            .unwrap();
        seen.extend_from_slice(&buf[..n]);
        let text = String::from_utf8_lossy(&seen).into_owned();
        if text.contains(needle) {
            return text;
        }
        assert!(n > 0, "connection closed before {needle:?}: {text:?}");
    }
}

// --- the tests -------------------------------------------------------------

#[tokio::test]
async fn streams_tokens_then_usage() {
    let sim = FakeLlamaSwap::start(options(&["m"], 3)).await;
    assert_eq!(PROMPT_TOKENS, 10);

    // OpenAI chat: token events, one usage event with empty `choices`, [DONE].
    let response = post(&sim, "/v1/chat/completions", &body("m", true)).await;
    assert_eq!(response.status(), 200);
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let (blocks, end) = Blocks::new(response).all().await;
    assert_eq!(end, End::Complete);
    assert_eq!(blocks.len(), 5, "{blocks:#?}");
    for (i, block) in blocks[..3].iter().enumerate() {
        let event = data(block);
        assert_eq!(event["object"], "chat.completion.chunk");
        assert_eq!(event["model"], "m");
        assert_eq!(event["choices"][0]["delta"]["content"], format!("tok{i} "));
        let finish = if i == 2 { json!("stop") } else { Value::Null };
        assert_eq!(event["choices"][0]["finish_reason"], finish, "event {i}");
    }
    assert_eq!(data(&blocks[0])["choices"][0]["delta"]["role"], "assistant");
    let usage = data(&blocks[3]);
    assert_eq!(usage["choices"], json!([]));
    assert_eq!(
        usage["usage"],
        json!({"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13})
    );
    assert_eq!(blocks[4], "data: [DONE]");

    // OpenAI completions: same shape with `text`.
    let (blocks, _) = Blocks::new(post(&sim, "/v1/completions", &body("m", true)).await)
        .all()
        .await;
    assert_eq!(blocks.len(), 5, "{blocks:#?}");
    assert_eq!(data(&blocks[1])["choices"][0]["text"], "tok1 ");
    assert_eq!(data(&blocks[3])["choices"], json!([]));
    assert_eq!(data(&blocks[3])["usage"]["completion_tokens"], 3);
    assert_eq!(blocks[4], "data: [DONE]");

    // OpenAI responses: typed events, usage in `response.completed`, [DONE].
    let (blocks, _) = Blocks::new(post(&sim, "/v1/responses", &body("m", true)).await)
        .all()
        .await;
    assert_eq!(blocks.len(), 5, "{blocks:#?}");
    for (i, block) in blocks[..3].iter().enumerate() {
        assert_eq!(event_name(block), "response.output_text.delta");
        assert_eq!(data(block)["delta"], format!("tok{i} "));
    }
    assert_eq!(event_name(&blocks[3]), "response.completed");
    assert_eq!(
        data(&blocks[3])["response"]["usage"],
        json!({"input_tokens": 10, "output_tokens": 3, "total_tokens": 13})
    );
    assert_eq!(blocks[4], "data: [DONE]");

    // Anthropic messages: the documented event sequence, no [DONE].
    let response = post(&sim, "/v1/messages", &body("m", true)).await;
    assert_eq!(response.headers()["content-type"], "text/event-stream");
    let (blocks, end) = Blocks::new(response).all().await;
    assert_eq!(end, End::Complete);
    let names: Vec<_> = blocks.iter().map(|b| event_name(b)).collect();
    assert_eq!(
        names,
        [
            "message_start",
            "content_block_start",
            "content_block_delta",
            "content_block_delta",
            "content_block_delta",
            "content_block_stop",
            "message_delta",
            "message_stop"
        ]
    );
    for block in &blocks {
        assert_eq!(data(block)["type"], event_name(block));
    }
    assert_eq!(
        data(&blocks[0])["message"]["usage"],
        json!({"input_tokens": 10, "output_tokens": 0})
    );
    assert_eq!(
        data(&blocks[3])["delta"],
        json!({"type": "text_delta", "text": "tok1 "})
    );
    assert_eq!(data(&blocks[6])["usage"], json!({"output_tokens": 3}));
    assert_eq!(data(&blocks[6])["delta"]["stop_reason"], "end_turn");

    // No tokens: just the final events.
    let empty = FakeLlamaSwap::start(options(&["m"], 0)).await;
    let (blocks, _) = Blocks::new(post(&empty, "/v1/chat/completions", &body("m", true)).await)
        .all()
        .await;
    assert_eq!(blocks.len(), 2, "{blocks:#?}");
    assert_eq!(data(&blocks[0])["usage"]["completion_tokens"], 0);
    assert_eq!(data(&blocks[0])["usage"]["total_tokens"], 10);

    // When the last event is on the wire the call is over for the node.
    assert_eq!(sim.in_flight(), 0);
}

#[tokio::test]
async fn non_streaming_replies_carry_deterministic_usage() {
    let sim = FakeLlamaSwap::start(options(&["m"], 3)).await;
    let text = "tok0 tok1 tok2 ";

    let reply = post(&sim, "/v1/chat/completions", &body("m", false)).await;
    assert_eq!(reply.status(), 200);
    assert_eq!(reply.headers()["content-type"], "application/json");
    let reply = json_of(reply).await;
    assert_eq!(reply["object"], "chat.completion");
    assert_eq!(reply["model"], "m");
    assert_eq!(reply["choices"][0]["message"]["content"], text);
    assert_eq!(reply["choices"][0]["finish_reason"], "stop");
    assert_eq!(
        reply["usage"],
        json!({"prompt_tokens": 10, "completion_tokens": 3, "total_tokens": 13})
    );

    let reply = json_of(post(&sim, "/v1/completions", &body("m", false)).await).await;
    assert_eq!(reply["object"], "text_completion");
    assert_eq!(reply["choices"][0]["text"], text);
    assert_eq!(reply["usage"]["completion_tokens"], 3);

    let reply = json_of(post(&sim, "/v1/responses", &body("m", false)).await).await;
    assert_eq!(reply["object"], "response");
    assert_eq!(reply["status"], "completed");
    assert_eq!(reply["output"][0]["content"][0]["text"], text);
    assert_eq!(
        reply["usage"],
        json!({"input_tokens": 10, "output_tokens": 3, "total_tokens": 13})
    );

    let reply = json_of(post(&sim, "/v1/messages", &body("m", false)).await).await;
    assert_eq!(reply["type"], "message");
    assert_eq!(reply["content"][0]["text"], text);
    assert_eq!(reply["stop_reason"], "end_turn");
    assert_eq!(
        reply["usage"],
        json!({"input_tokens": 10, "output_tokens": 3})
    );

    // Embeddings and token counts generate nothing: only the prompt counts,
    // and `stream` does not turn them into streams.
    let reply = json_of(post(&sim, "/v1/embeddings", &body("m", true)).await).await;
    assert_eq!(reply["data"][0]["embedding"], json!([0.25, 0.5, 0.75, 1.0]));
    assert_eq!(
        reply["usage"],
        json!({"prompt_tokens": 10, "total_tokens": 10})
    );
    let reply = json_of(post(&sim, "/v1/messages/count_tokens", &body("m", true)).await).await;
    assert_eq!(reply, json!({"input_tokens": 10}));

    // The model list is not an inference call.
    let reply = json_of(get(&sim, "/v1/models").await).await;
    assert_eq!(reply["object"], "list");
    assert_eq!(reply["data"][0]["id"], "m");
    assert_eq!(sim.requests().len(), 6);
}

#[tokio::test]
async fn reply_text_is_the_text_of_every_token_on_every_path() {
    let mut opts = options(&["m"], 3);
    opts.reply_text = Some("SENTINEL-7f3a ".to_string());
    let sim = FakeLlamaSwap::start(opts).await;
    let token = "SENTINEL-7f3a ";
    let whole = token.repeat(3);

    // Not streamed: the text is the token three times over.
    let reply = json_of(post(&sim, "/v1/chat/completions", &body("m", false)).await).await;
    assert_eq!(reply["choices"][0]["message"]["content"], whole);
    let reply = json_of(post(&sim, "/v1/completions", &body("m", false)).await).await;
    assert_eq!(reply["choices"][0]["text"], whole);
    let reply = json_of(post(&sim, "/v1/responses", &body("m", false)).await).await;
    assert_eq!(reply["output"][0]["content"][0]["text"], whole);
    let reply = json_of(post(&sim, "/v1/messages", &body("m", false)).await).await;
    assert_eq!(reply["content"][0]["text"], whole);
    // The numbers do not depend on the text.
    assert_eq!(
        reply["usage"],
        json!({"input_tokens": 10, "output_tokens": 3})
    );

    // Streamed: every token event carries it, and nothing else in the stream does.
    let stream = |path: &'static str| async {
        let (blocks, end) = Blocks::new(post(&sim, path, &body("m", true)).await)
            .all()
            .await;
        assert_eq!(end, End::Complete);
        blocks
    };
    let blocks = stream("/v1/chat/completions").await;
    for block in &blocks[..3] {
        assert_eq!(data(block)["choices"][0]["delta"]["content"], token);
    }
    assert_eq!(data(&blocks[3])["usage"]["completion_tokens"], 3);
    assert_eq!(blocks.len(), 5);
    let blocks = stream("/v1/completions").await;
    assert_eq!(data(&blocks[2])["choices"][0]["text"], token);
    let blocks = stream("/v1/responses").await;
    for block in &blocks[..3] {
        assert_eq!(data(block)["delta"], token);
    }
    let blocks = stream("/v1/messages").await;
    let deltas: Vec<_> = blocks
        .iter()
        .filter(|block| event_name(block) == "content_block_delta")
        .map(|block| data(block)["delta"]["text"].clone())
        .collect();
    assert_eq!(deltas, [token, token, token]);

    // Only the answer has it: not the other endpoints, not the replies to
    // calls that generate nothing, and the default stays as it was.
    let reply = post(&sim, "/v1/embeddings", &body("m", false)).await;
    assert!(!reply.text().await.unwrap().contains("SENTINEL"));
    let plain = FakeLlamaSwap::start(options(&["m"], 2)).await;
    let reply = json_of(post(&plain, "/v1/chat/completions", &body("m", false)).await).await;
    assert_eq!(reply["choices"][0]["message"]["content"], "tok0 tok1 ");
}

#[tokio::test]
async fn load_time_and_token_delay_apply_to_unloaded_models_and_tokens() {
    let mut opts = options(&["m"], 5);
    opts.load_time = Duration::from_millis(1000);
    opts.token_delay = Duration::from_millis(10);
    let sim = FakeLlamaSwap::start(opts).await;

    // Cold: load, then every token. A sleep never ends early, so lower
    // bounds are safe.
    let started = Instant::now();
    let response = post(&sim, "/v1/chat/completions", &body("m", false)).await;
    assert_eq!(response.status(), 200);
    assert!(
        started.elapsed() >= Duration::from_millis(1050),
        "{:?}",
        started.elapsed()
    );

    // Warm: the load is not paid again. A call that did pay it would take at
    // least 1050 ms, so this bound separates the two by a wide margin
    // however slow the machine is.
    let started = Instant::now();
    post(&sim, "/v1/chat/completions", &body("m", false)).await;
    assert!(started.elapsed() >= Duration::from_millis(50));
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );

    // Embeddings generate no tokens, so a cold one costs only the load.
    let mut opts = options(&["m"], 50);
    opts.load_time = Duration::from_millis(100);
    opts.token_delay = Duration::from_millis(100);
    let sim = FakeLlamaSwap::start(opts).await;
    let started = Instant::now();
    post(&sim, "/v1/embeddings", &body("m", false)).await;
    assert!(started.elapsed() >= Duration::from_millis(100));
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );
}

#[tokio::test]
async fn streaming_takes_load_time_plus_every_token() {
    let mut opts = options(&["m"], 6);
    opts.load_time = Duration::from_millis(80);
    opts.token_delay = Duration::from_millis(25);
    let sim = FakeLlamaSwap::start(opts).await;

    let started = Instant::now();
    let response = post(&sim, "/v1/chat/completions", &body("m", true)).await;
    // The headers come with the loaded model, before the first token.
    assert!(started.elapsed() >= Duration::from_millis(80));
    let headers_at = started.elapsed();
    let (blocks, _) = Blocks::new(response).all().await;
    assert_eq!(blocks.len(), 8);
    assert!(
        started.elapsed() >= Duration::from_millis(80 + 6 * 25),
        "{:?}",
        started.elapsed()
    );
    assert!(started.elapsed() > headers_at);
}

#[tokio::test]
async fn swaps_one_model_at_a_time() {
    // Loads and answers last 300 ms each: the states below (`starting`, then
    // `ready` while the answer is computed) are visible for that long, which
    // polling every few milliseconds cannot miss.
    let mut opts = options(&["a", "b"], 5);
    opts.load_time = Duration::from_millis(300);
    opts.token_delay = Duration::from_millis(60);
    let sim = FakeLlamaSwap::start(opts).await;
    let (load, tokens) = (Duration::from_millis(300), Duration::from_millis(300));

    // `a` loads and starts streaming.
    let started = Instant::now();
    let mut a = Blocks::new(post(&sim, "/v1/chat/completions", &body("a", true)).await);
    assert!(a.next().await.is_ok());
    assert!(running_is(&running(&sim).await, "a", "ready"));

    // A call for `b` arrives and has to wait: `a` stays loaded and serving.
    let b = {
        let (url, body) = (sim.url(), body("b", false));
        tokio::spawn(async move {
            let response = client()
                .post(format!("{url}/v1/chat/completions"))
                .body(body)
                .send()
                .await
                .unwrap();
            (response.status(), Instant::now())
        })
    };
    eventually("both calls to be in flight", || async {
        sim.in_flight() == 2
    })
    .await;
    assert!(running_is(&running(&sim).await, "a", "ready"));
    assert!(!b.is_finished());

    // `a` finishes; only then does `b` load.
    let (rest, end) = a.all().await;
    assert_eq!(end, End::Complete);
    assert_eq!(rest.last().unwrap(), "data: [DONE]");
    eventually("b to start loading", || async {
        running_is(&running(&sim).await, "b", "starting")
    })
    .await;
    eventually("b to be ready", || async {
        running_is(&running(&sim).await, "b", "ready")
    })
    .await;

    let (status, finished_at) = b.await.unwrap();
    assert_eq!(status, 200);
    // `a` alone needs load + tokens, `b` then needs its own load + tokens:
    // overlapping them would finish well before this.
    assert!(
        finished_at.duration_since(started) >= 2 * (load + tokens),
        "{:?}",
        finished_at.duration_since(started)
    );
    assert_eq!(sim.in_flight(), 0);
    assert_eq!(sim.cancelled(), 0);
}

#[tokio::test]
async fn calls_for_the_loaded_model_run_in_parallel() {
    let mut opts = options(&["m"], 20);
    opts.token_delay = Duration::from_millis(60);
    let sim = FakeLlamaSwap::start(opts).await;

    let mut first = Blocks::new(post(&sim, "/v1/chat/completions", &body("m", true)).await);
    assert!(first.next().await.is_ok());
    // The second call gets its response while the first still has about 1.1 s
    // of tokens to go: it did not wait for it.
    let second = post(&sim, "/v1/chat/completions", &body("m", true)).await;
    assert_eq!(second.status(), 200);
    assert_eq!(sim.in_flight(), 2);
    let (a, _) = first.all().await;
    let (b, _) = Blocks::new(second).all().await;
    assert_eq!((a.len(), b.len()), (21, 22));
}

#[tokio::test]
async fn model_names_are_plain_strings_and_aliases_run_the_target() {
    // Names are whatever llama-swap is configured with: slashes included.
    let (big, small) = ("gufo/qwen4-35b-a3b", "gufo/embed-small");
    let mut opts = options(&[big, small], 2);
    opts.aliases = BTreeMap::from([
        ("qwen".to_string(), big.to_string()),
        ("ghost".to_string(), "gufo/missing".to_string()),
    ]);
    opts.load_time = Duration::from_millis(600);
    let sim = FakeLlamaSwap::start(opts).await;

    // Cold, by alias: the target is what loads and what `/running` reports.
    let call = {
        let (url, body) = (sim.url(), body("qwen", false));
        tokio::spawn(async move {
            let response = client()
                .post(format!("{url}/v1/chat/completions"))
                .body(body)
                .send()
                .await
                .unwrap();
            json_of(response).await
        })
    };
    eventually("the target to be starting", || async {
        running_is(&running(&sim).await, big, "starting")
    })
    .await;
    // Replies name the model that ran.
    assert_eq!(call.await.unwrap()["model"], big);
    assert!(running_is(&running(&sim).await, big, "ready"));

    // Loaded: the full name and the alias are the same model, with no reload
    // (each call would take at least 600 ms), and neither changes what is
    // running. Each call has half that to answer, one client for all of them.
    let client = client();
    for name in [big, "qwen", big, "qwen"] {
        let started = Instant::now();
        let response = client
            .post(format!("{}/v1/chat/completions", sim.url()))
            .body(body(name, false))
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{name}");
        assert!(
            started.elapsed() < Duration::from_millis(300),
            "{name}: {:?}",
            started.elapsed()
        );
        assert!(running_is(&running(&sim).await, big, "ready"), "{name}");
    }

    // The record keeps the name as the client wrote it.
    let names: Vec<_> = sim.requests().into_iter().map(|r| r.model).collect();
    assert_eq!(names, ["qwen", big, "qwen", big, "qwen"]);

    // Only models are listed, and only they can be asked for by name; an
    // alias to a model that does not exist is as unknown as any other name.
    let listed = json_of(get(&sim, "/v1/models").await).await;
    let ids: Vec<_> = listed["data"]
        .as_array()
        .unwrap()
        .iter()
        .map(|entry| entry["id"].as_str().unwrap())
        .collect();
    assert_eq!(ids, [small, big]);
    for unknown in ["ghost", "gufo", "gufo/", "QWEN"] {
        let response = post(&sim, "/v1/chat/completions", &body(unknown, false)).await;
        assert_eq!(response.status(), 404, "{unknown}");
    }

    // The other model, by its name, swaps in as usual.
    let swap = post(&sim, "/v1/embeddings", &body(small, false)).await;
    assert_eq!(swap.status(), 200);
    assert!(running_is(&running(&sim).await, small, "ready"));
}

#[tokio::test]
async fn running_reports_starting_then_ready() {
    let mut opts = options(&["m"], 1);
    opts.load_time = Duration::from_millis(600);
    let sim = FakeLlamaSwap::start(opts).await;
    assert_eq!(running(&sim).await, json!({"running": []}));

    let call = {
        let (url, body) = (sim.url(), body("m", false));
        tokio::spawn(async move {
            client()
                .post(format!("{url}/v1/chat/completions"))
                .body(body)
                .send()
                .await
                .unwrap()
                .status()
        })
    };
    eventually("m to be starting", || async {
        running_is(&running(&sim).await, "m", "starting")
    })
    .await;
    assert!(!call.is_finished());
    eventually("m to be ready", || async {
        running_is(&running(&sim).await, "m", "ready")
    })
    .await;
    assert_eq!(call.await.unwrap(), 200);
    // It stays loaded once the call is over.
    assert!(running_is(&running(&sim).await, "m", "ready"));

    let health = get(&sim, "/health").await;
    assert_eq!(health.status(), 200);
    assert_eq!(health.text().await.unwrap(), "OK");
}

#[tokio::test]
async fn pause_rejects_and_resume_accepts() {
    let sim = FakeLlamaSwap::start(options(&["m"], 2)).await;
    assert_eq!(
        post(&sim, "/v1/chat/completions", &body("m", false))
            .await
            .status(),
        200
    );
    assert!(!sim.is_paused());

    let paused = post(&sim, "/api/models/pause", "").await;
    assert_eq!(paused.status(), 200);
    assert_eq!(json_of(paused).await, json!({"paused": true}));
    assert!(sim.is_paused());
    // Paused means unloaded, and every inference path says 503.
    assert_eq!(running(&sim).await, json!({"running": []}));
    for path in [
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/responses",
        "/v1/embeddings",
        "/v1/messages",
        "/v1/messages/count_tokens",
    ] {
        let response = post(&sim, path, &body("m", false)).await;
        assert_eq!(response.status(), 503, "{path}");
        let error = "all inference is paused";
        let error = swap_error("server_error", "service_unavailable", error);
        assert_eq!(response.text().await.unwrap(), error);
    }
    // The rest of the API keeps answering.
    assert_eq!(get(&sim, "/health").await.status(), 200);
    assert_eq!(get(&sim, "/v1/models").await.status(), 200);
    // The refused calls reached the node and are on record.
    assert_eq!(sim.requests().len(), 7);
    assert_eq!(sim.in_flight(), 0);

    let resumed = post(&sim, "/api/models/resume", "").await;
    assert_eq!(json_of(resumed).await, json!({"paused": false}));
    assert!(!sim.is_paused());
    assert_eq!(
        post(&sim, "/v1/chat/completions", &body("m", false))
            .await
            .status(),
        200
    );
    assert!(running_is(&running(&sim).await, "m", "ready"));
}

/// The error of llama-swap itself, as v286 writes it.
fn swap_error(kind: &str, code: &str, message: &str) -> String {
    format!(
        r#"{{"src":"llama-swap","error":{{"message":"{message}","type":"{kind}","param":null,"code":"{code}"}}}}"#
    )
}

/// What a call that is not streamed gets, on a connection of its own.
fn whole_call(sim: &FakeLlamaSwap, model: &str) -> tokio::task::JoinHandle<(u16, String)> {
    let (url, body) = (sim.url(), body(model, false));
    tokio::spawn(async move {
        let call = client().post(format!("{url}/v1/chat/completions"));
        let response = call.body(body).send().await.unwrap();
        let status = response.status().as_u16();
        (status, response.text().await.unwrap())
    })
}

/// A stream that is over without a word about it: no last event, and nothing
/// that says how the answer ended.
fn assert_cut_short((blocks, end): (Vec<String>, End)) {
    assert_eq!(end, End::Complete);
    for block in blocks {
        assert_ne!(block, "data: [DONE]");
        assert_eq!(data(&block)["choices"][0]["finish_reason"], Value::Null);
    }
}

#[tokio::test]
async fn pause_stops_calls_in_progress_and_answers_when_they_are_gone() {
    let mut opts = options(&["a", "b"], 40);
    opts.load_time = Duration::from_millis(50);
    opts.token_delay = Duration::from_millis(25);
    let sim = FakeLlamaSwap::start(opts).await;

    let mut streaming = Blocks::new(post(&sim, "/v1/chat/completions", &body("a", true)).await);
    assert!(streaming.next().await.is_ok());
    let whole = whole_call(&sim, "a");
    eventually("two calls", || async { sim.in_flight() == 2 }).await;
    let waiting = whole_call(&sim, "b");
    eventually("three calls", || async { sim.in_flight() == 3 }).await;

    let paused = post(&sim, "/api/models/pause", "").await;
    assert_eq!(paused.status(), 200);
    // The answer comes once nothing is left running.
    assert_eq!(sim.in_flight(), 0);
    assert_eq!(running(&sim).await, json!({"running": []}));
    // The call for the other model had not got to an engine.
    let unloaded = "unspecific error: group: model unloaded";
    let unloaded = swap_error("server_error", "internal_error", unloaded);
    assert_eq!(waiting.await.unwrap(), (500, unloaded));
    assert_eq!(whole.await.unwrap(), (502, String::new()));
    assert_cut_short(streaming.all().await);
    // Calls stopped by the node are not calls the client gave up.
    assert_eq!(sim.cancelled(), 0);
}

#[tokio::test]
async fn pause_stops_a_call_whose_model_is_loading() {
    let mut opts = options(&["m"], 1);
    opts.load_time = Duration::from_secs(10);
    let sim = FakeLlamaSwap::start(opts).await;
    let call = whole_call(&sim, "m");
    eventually("the model to be loading", || async {
        running_is(&running(&sim).await, "m", "starting")
    })
    .await;
    post(&sim, "/api/models/pause", "").await;
    let message = "unspecific error: group: model unloaded";
    let error = swap_error("server_error", "internal_error", message);
    assert_eq!(call.await.unwrap(), (500, error));
    assert_eq!(running(&sim).await, json!({"running": []}));
}

#[tokio::test]
async fn a_dead_engine_ends_its_calls_and_starts_again() {
    let mut opts = options(&["a", "b"], 10);
    // Long enough to be seen loading, on a busy machine too.
    opts.load_time = Duration::from_millis(200);
    opts.token_delay = Duration::from_millis(50);
    let sim = FakeLlamaSwap::start(opts).await;

    let mut streaming = Blocks::new(post(&sim, "/v1/chat/completions", &body("a", true)).await);
    assert!(streaming.next().await.is_ok());
    let whole = whole_call(&sim, "a");
    eventually("two calls", || async { sim.in_flight() == 2 }).await;
    let waiting = whole_call(&sim, "b");
    eventually("three calls", || async { sim.in_flight() == 3 }).await;
    sim.kill_engine();
    assert_eq!(whole.await.unwrap(), (502, String::new()));
    assert_cut_short(streaming.all().await);
    // The one that waits for another model has lost nothing.
    assert_eq!(waiting.await.unwrap().0, 200);
    // Nobody has to do anything for the engine to come back.
    assert_eq!(whole_call(&sim, "a").await.unwrap().0, 200);

    // It dies while it starts.
    let call = whole_call(&sim, "b");
    eventually("the model to be loading", || async {
        running_is(&running(&sim).await, "b", "starting")
    })
    .await;
    sim.kill_engine();
    let message = "unspecific error: upstream command exited prematurely";
    let error = swap_error("server_error", "internal_error", message);
    assert_eq!(call.await.unwrap(), (500, error));
    assert_eq!((sim.in_flight(), sim.cancelled()), (0, 0));
}

#[tokio::test]
async fn a_death_that_is_not_noticed_at_once_is_a_502_until_it_is() {
    let mut opts = options(&["a", "b"], 2);
    opts.token_delay = Duration::from_millis(100);
    opts.notice_time = Duration::from_millis(400);
    let sim = FakeLlamaSwap::start(opts).await;

    for other_model in [false, true] {
        let mut streaming = Blocks::new(post(&sim, "/v1/chat/completions", &body("a", true)).await);
        assert!(streaming.next().await.is_ok());
        sim.kill_engine();
        assert_cut_short(streaming.all().await);
        assert!(running_is(&running(&sim).await, "a", "ready"));
        for _ in 0..2 {
            assert_eq!(whole_call(&sim, "a").await.unwrap(), (502, String::new()));
        }
        if other_model {
            // It takes the place of the dead one, and keeps it.
            assert_eq!(whole_call(&sim, "b").await.unwrap().0, 200);
            tokio::time::sleep(Duration::from_millis(400)).await;
            assert!(running_is(&running(&sim).await, "b", "ready"));
        } else {
            eventually("nothing to be loaded", || async {
                running(&sim).await == json!({"running": []})
            })
            .await;
        }
        assert_eq!(whole_call(&sim, "a").await.unwrap().0, 200);
    }
    assert_eq!((sim.in_flight(), sim.cancelled()), (0, 0));
}

#[tokio::test]
async fn pause_survives_a_restart_of_the_listener() {
    let sim = FakeLlamaSwap::start(options(&["m"], 1)).await;
    post(&sim, "/api/models/pause", "").await;
    sim.set_ready(false);
    sim.set_ready(true);
    assert!(sim.is_paused());
    assert_eq!(
        post(&sim, "/v1/chat/completions", &body("m", false))
            .await
            .status(),
        503
    );
}

#[tokio::test]
async fn events_send_snapshot_then_updates() {
    // The call lasts 800 ms: time enough to see it from two readers.
    let mut opts = options(&["m"], 8);
    opts.token_delay = Duration::from_millis(100);
    let sim = FakeLlamaSwap::start(opts).await;

    let mut events = Blocks::new(get(&sim, "/api/events").await);
    // What opening the stream sends, in the order of the real llama-swap. The
    // last one is the list of calls in flight, empty here.
    let mut kinds = Vec::new();
    let mut pause = None;
    let snapshot = loop {
        let message = Message::parse(&events.next().await.unwrap());
        kinds.push(message.kind.clone());
        match message.kind.as_str() {
            "pauseChanged" => pause = Some(message.data_json()),
            "inflight" => break message,
            _ => {}
        }
    };
    assert_eq!(
        kinds,
        [
            "modelStatus",
            "uiConfig",
            "profileChanged",
            "pauseChanged",
            "inflight"
        ]
    );
    // Go leaves out an empty list: so does the fake.
    assert_eq!(snapshot.data_json(), json!({"operation": "snapshot"}));
    let paused = |paused| json!({"paused": paused, "models": {}});
    assert_eq!(pause, Some(paused(false)));

    // A call shows up as an upsert (repeated while it runs) and goes with a
    // remove carrying the same id.
    let call = {
        let (url, body) = (sim.url(), body("m", true));
        tokio::spawn(async move {
            let response = client()
                .post(format!("{url}/v1/chat/completions"))
                .body(body)
                .send()
                .await
                .unwrap();
            Blocks::new(response).all().await
        })
    };
    eventually("the call to be in flight", || async {
        sim.in_flight() == 1
    })
    .await;

    // Somebody who connects now gets the call in the snapshot.
    let mut late = Blocks::new(get(&sim, "/api/events").await);
    let late_snapshot = loop {
        let message = Message::parse(&late.next().await.unwrap());
        if message.kind == "inflight" {
            break message.data_json();
        }
    };
    assert_eq!(late_snapshot["operation"], "snapshot");
    let listed = &late_snapshot["requests"];
    assert_eq!(listed.as_array().unwrap().len(), 1, "{late_snapshot}");
    assert_eq!(listed[0]["id"], "1");
    assert_eq!(listed[0]["model"], "m");
    assert_eq!(listed[0]["req_path"], "/v1/chat/completions");
    assert_eq!(listed[0]["method"], "POST");

    let mut operations = Vec::new();
    let mut statuses = 0;
    loop {
        let message = Message::parse(&events.next().await.unwrap());
        match message.kind.as_str() {
            "modelStatus" => statuses += 1,
            "inflight" => {
                let update = message.data_json();
                let operation = update["operation"].as_str().unwrap().to_string();
                match operation.as_str() {
                    "upsert" => {
                        assert_eq!(update["request"]["id"], "1");
                        assert_eq!(update["request"]["model"], "m");
                        assert!(update.get("id").is_none() && update.get("requests").is_none());
                    }
                    "remove" => {
                        assert_eq!(update["id"], "1");
                        assert!(update.get("request").is_none());
                    }
                    other => panic!("unexpected operation {other}"),
                }
                operations.push(operation);
                if operations.last().unwrap() == "remove" {
                    break;
                }
            }
            other => panic!("unexpected message {other}"),
        }
    }
    assert!(operations.len() >= 3, "{operations:?}");
    assert!(
        operations[..operations.len() - 1]
            .iter()
            .all(|op| op == "upsert")
    );
    // The model was loaded for the call, which `modelStatus` announced.
    assert!(statuses >= 1);
    let (blocks, end) = call.await.unwrap();
    assert_eq!((blocks.len(), end), (10, End::Complete));

    // The pause is announced before the model goes.
    post(&sim, "/api/models/pause", "").await;
    let message = Message::parse(&events.next().await.unwrap());
    assert_eq!(message.kind, "pauseChanged");
    assert_eq!(message.data_json(), paused(true));
}

/// The next `inflight` message of a stream.
async fn next_inflight(events: &mut Blocks) -> Value {
    loop {
        let message = Message::parse(&events.next().await.unwrap());
        if message.kind == "inflight" {
            return message.data_json();
        }
    }
}

#[tokio::test]
async fn losing_events_hides_the_calls_from_the_open_streams_only() {
    let sim = FakeLlamaSwap::start(options(&["m"], 1)).await;
    let mut events = Blocks::new(get(&sim, "/api/events").await);
    assert_eq!(next_inflight(&mut events).await["operation"], "snapshot");

    sim.set_losing_events(true);
    let path = "/v1/chat/completions";
    assert_eq!(post(&sim, path, &body("m", false)).await.status(), 200);
    sim.set_losing_events(false);
    assert_eq!(post(&sim, path, &body("m", false)).await.status(), 200);
    // The stream is still open, and the first thing it hears of is the second
    // call.
    let update = next_inflight(&mut events).await;
    assert_eq!(update["operation"], "upsert");
    assert_eq!(update["request"]["id"], "2");
}

/// One message of `/api/events`, with the exact bytes it came in.
struct Message {
    kind: String,
    data: String,
}

impl Message {
    fn parse(block: &str) -> Self {
        // `event:message` and `data:` with no space after the colon, and
        // `type` before `data` in the JSON.
        let json = block
            .strip_prefix("event:message\ndata:{\"type\":\"")
            .unwrap_or_else(|| panic!("unexpected framing: {block:?}"));
        let envelope: Value = serde_json::from_str(&block["event:message\ndata:".len()..]).unwrap();
        assert!(
            json.starts_with(envelope["type"].as_str().unwrap()),
            "{block:?}"
        );
        assert!(
            block.contains(",\"data\":\""),
            "data must be a string: {block:?}"
        );
        Self {
            kind: envelope["type"].as_str().unwrap().to_string(),
            data: envelope["data"].as_str().unwrap().to_string(),
        }
    }

    /// The JSON inside `data`.
    fn data_json(&self) -> Value {
        serde_json::from_str(&self.data).unwrap()
    }
}

#[tokio::test]
async fn requires_api_key() {
    let mut opts = options(&["m"], 1);
    opts.api_key = Some("secret".into());
    let sim = FakeLlamaSwap::start(opts).await;

    let routes = [
        ("GET", "/running"),
        ("GET", "/v1/models"),
        ("GET", "/api/events"),
        ("POST", "/api/models/pause"),
        ("POST", "/api/models/resume"),
        ("POST", "/v1/chat/completions"),
    ];
    let wrong_credentials: [Option<(&str, &str)>; 6] = [
        None,
        Some(("authorization", "Bearer wrong")),
        Some(("authorization", "Bearer secretx")),
        Some(("authorization", "secret")),
        Some(("authorization", "Basic c2VjcmV0")),
        Some(("x-api-key", "secret")),
    ];
    for (method, path) in routes {
        for credentials in wrong_credentials {
            let mut request = client()
                .request(method.parse().unwrap(), format!("{}{path}", sim.url()))
                .body(body("m", false));
            if let Some((name, value)) = credentials {
                request = request.header(name, value);
            }
            let response = request.send().await.unwrap();
            assert_eq!(
                response.status(),
                401,
                "{method} {path} with {credentials:?}"
            );
        }
    }
    let refused = get(&sim, "/running").await.text().await.unwrap();
    let message = "unauthorized: invalid or missing API key";
    let error = swap_error("authentication_error", "unauthorized", message);
    assert_eq!(refused, error);
    // Whether it is there at all is no secret.
    assert_eq!(get(&sim, "/health").await.status(), 200);
    // Refused calls are not recorded, tracked or obeyed.
    assert!(sim.requests().is_empty());
    assert_eq!(sim.in_flight(), 0);
    assert!(!sim.is_paused());

    let authorized = |method: &str, path: &str| {
        client()
            .request(method.parse().unwrap(), format!("{}{path}", sim.url()))
            .header("authorization", "Bearer secret")
            .body(body("m", false))
            .send()
    };
    assert_eq!(authorized("GET", "/health").await.unwrap().status(), 200);
    assert_eq!(authorized("GET", "/running").await.unwrap().status(), 200);
    assert_eq!(authorized("GET", "/v1/models").await.unwrap().status(), 200);
    assert_eq!(
        authorized("POST", "/v1/chat/completions")
            .await
            .unwrap()
            .status(),
        200
    );
    assert_eq!(sim.requests().len(), 1);
}

#[tokio::test]
async fn records_body_bytes_verbatim() {
    let sim = FakeLlamaSwap::start(options(&["m"], 1)).await;

    // Odd spacing, key order, an unknown field, a number no float holds, a
    // unicode escape next to raw UTF-8 and a trailing CRLF: none of it may change.
    let odd = b"  {\"z\" :1 ,\"big\":12345678901234567890123,\n\t\"model\"\t: \"m\" ,\r\n \"txt\":\"\\u00e8 \xc3\xa8\", \"stream\" : false}\r\n";
    let paths = [
        "/v1/chat/completions",
        "/v1/completions",
        "/v1/responses",
        "/v1/embeddings",
        "/v1/messages",
        "/v1/messages/count_tokens",
    ];
    for path in paths {
        let response = client()
            .post(format!("{}{path}", sim.url()))
            .body(odd.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(response.status(), 200, "{path}");
    }
    let recorded = sim.requests();
    assert_eq!(recorded.len(), paths.len());
    for (record, path) in recorded.iter().zip(paths) {
        assert_eq!(
            *record,
            RecordedRequest {
                path: path.into(),
                body: Bytes::from_static(odd),
                model: "m".into()
            }
        );
    }

    // Calls the fake refuses are on record too, byte for byte, with the model
    // it could read (none for a body that is not JSON).
    let refused: [(&[u8], &str); 5] = [
        (b"not json at all", ""),
        (b"{\"stream\":false}", ""),
        (b"{\"model\":\"nope\",\"x\":1}", "nope"),
        (b"{\"model\":\"m\",\"model\":\"m\"}", ""),
        (b"", ""),
    ];
    for (bytes, _) in refused {
        let response = client()
            .post(format!("{}/v1/chat/completions", sim.url()))
            .body(bytes.to_vec())
            .send()
            .await
            .unwrap();
        assert_eq!(
            response.status(),
            404,
            "{:?}",
            String::from_utf8_lossy(bytes)
        );
    }
    let recorded = sim.requests();
    for ((bytes, model), record) in refused.iter().zip(&recorded[paths.len()..]) {
        assert_eq!(record.body, Bytes::copy_from_slice(bytes));
        assert_eq!(record.model, *model);
    }
    // None of these held the model or lingered.
    assert_eq!(sim.in_flight(), 0);

    // Anything else is not an inference path.
    assert_eq!(post(&sim, "/v1/nothing", "{}").await.status(), 404);
    assert_eq!(get(&sim, "/v1/chat/completions").await.status(), 404);
    assert_eq!(sim.requests().len(), recorded.len());
}

#[tokio::test]
async fn client_disconnect_mid_stream_is_counted_and_frees_the_model() {
    let mut opts = options(&["a", "b"], 40);
    opts.load_time = Duration::from_millis(50);
    opts.token_delay = Duration::from_millis(100);
    let sim = FakeLlamaSwap::start(opts).await;

    let mut stream = raw_post(&sim, "/v1/chat/completions", &body("a", true)).await;
    read_until(&mut stream, "tok0").await;
    assert_eq!(sim.in_flight(), 1);
    assert_eq!(sim.cancelled(), 0);

    // The stream would run for another four seconds; the node notices at once.
    let gone = Instant::now();
    drop(stream);
    eventually("the disconnect to be noticed", || async {
        sim.cancelled() == 1 && sim.in_flight() == 0
    })
    .await;
    assert!(
        gone.elapsed() < Duration::from_millis(1000),
        "{:?}",
        gone.elapsed()
    );

    // The model is free: a call for the other one swaps in without waiting
    // for what is left of the abandoned stream.
    let started = Instant::now();
    assert_eq!(
        post(&sim, "/v1/embeddings", &body("b", false))
            .await
            .status(),
        200
    );
    assert!(
        started.elapsed() < Duration::from_millis(1000),
        "{:?}",
        started.elapsed()
    );
    assert!(running_is(&running(&sim).await, "b", "ready"));
    assert_eq!(sim.cancelled(), 1);
}

#[tokio::test]
async fn client_disconnect_is_noticed_while_the_stream_is_idle() {
    // The first token is three seconds away, so nothing is written for a
    // while: the node has to notice the closed connection by itself, not by
    // failing to write to it.
    let mut opts = options(&["m"], 3);
    opts.token_delay = Duration::from_secs(3);
    let sim = FakeLlamaSwap::start(opts).await;

    let mut stream = raw_post(&sim, "/v1/messages", &body("m", true)).await;
    read_until(&mut stream, "message_start").await;
    assert_eq!(sim.in_flight(), 1);
    let gone = Instant::now();
    drop(stream);
    eventually("the disconnect to be noticed", || async {
        sim.cancelled() == 1 && sim.in_flight() == 0
    })
    .await;
    assert!(
        gone.elapsed() < Duration::from_millis(1000),
        "{:?}",
        gone.elapsed()
    );
}

#[tokio::test]
async fn client_disconnect_while_waiting_is_counted() {
    // The load would take a second and a half: the call is gone long before.
    let mut opts = options(&["m", "other"], 40);
    opts.load_time = Duration::from_millis(1500);
    let sim = FakeLlamaSwap::start(opts).await;

    // During the load: the call goes, and so does the load.
    let loading = raw_post(&sim, "/v1/chat/completions", &body("m", false)).await;
    eventually("the model to be starting", || async {
        running_is(&running(&sim).await, "m", "starting")
    })
    .await;
    let gone = Instant::now();
    drop(loading);
    eventually("the disconnect to be noticed", || async {
        sim.cancelled() == 1 && sim.in_flight() == 0
    })
    .await;
    assert!(
        gone.elapsed() < Duration::from_millis(750),
        "{:?}",
        gone.elapsed()
    );
    assert_eq!(running(&sim).await, json!({"running": []}));

    // While the answer is being computed (not streaming: nothing is written
    // that could fail).
    let mut quick = options(&["m"], 40);
    quick.token_delay = Duration::from_millis(100);
    let sim = FakeLlamaSwap::start(quick).await;
    let computing = raw_post(&sim, "/v1/chat/completions", &body("m", false)).await;
    eventually("the call to be in flight", || async {
        sim.in_flight() == 1
    })
    .await;
    let gone = Instant::now();
    drop(computing);
    eventually("the disconnect to be noticed", || async {
        sim.cancelled() == 1 && sim.in_flight() == 0
    })
    .await;
    assert!(
        gone.elapsed() < Duration::from_millis(1000),
        "{:?}",
        gone.elapsed()
    );
}

#[tokio::test]
async fn not_ready_closes_connections_without_answering() {
    let sim = FakeLlamaSwap::start(options(&["m"], 1)).await;

    // A connection that is already open (clients keep them alive).
    let mut open = TcpStream::connect(address(&sim)).await.unwrap();
    open.write_all(b"GET /health HTTP/1.1\r\nHost: sim\r\n\r\n")
        .await
        .unwrap();
    read_until(&mut open, "OK").await;

    sim.set_ready(false);
    let mut rest = Vec::new();
    let n = timeout(WAIT, open.read_to_end(&mut rest))
        .await
        .unwrap()
        .unwrap_or(0);
    assert_eq!(
        (n, rest.len()),
        (0, 0),
        "open connection was not closed silently"
    );

    // A new connection is accepted and closed with nothing said.
    let mut fresh = TcpStream::connect(address(&sim)).await.unwrap();
    let _ = fresh
        .write_all(b"GET /health HTTP/1.1\r\nHost: sim\r\n\r\n")
        .await;
    let mut said = Vec::new();
    let _ = timeout(WAIT, fresh.read_to_end(&mut said)).await.unwrap();
    assert!(said.is_empty(), "{:?}", String::from_utf8_lossy(&said));
    assert!(
        client()
            .get(format!("{}/health", sim.url()))
            .send()
            .await
            .is_err()
    );

    // Back in business, with the same state as before.
    sim.set_ready(true);
    let health = get(&sim, "/health").await;
    assert_eq!(health.text().await.unwrap(), "OK");
}

#[tokio::test]
async fn not_ready_cuts_calls_in_progress_without_counting_them() {
    let mut opts = options(&["m"], 40);
    opts.token_delay = Duration::from_millis(30);
    let sim = FakeLlamaSwap::start(opts).await;
    let mut stream = Blocks::new(post(&sim, "/v1/chat/completions", &body("m", true)).await);
    assert!(stream.next().await.is_ok());

    sim.set_ready(false);
    let (_, end) = stream.all().await;
    assert_eq!(end, End::Broken);
    eventually("the call to be gone", || async { sim.in_flight() == 0 }).await;
    assert_eq!(sim.cancelled(), 0);
}

#[tokio::test]
async fn not_ready_cuts_a_call_that_has_no_answer_yet_without_a_byte() {
    let mut opts = options(&["m"], 1);
    opts.token_delay = Duration::from_secs(10);
    let sim = FakeLlamaSwap::start(opts).await;
    // More than once: what is wrong here may happen only now and then.
    for _ in 0..20 {
        let mut open = TcpStream::connect(address(&sim)).await.unwrap();
        let body = body("m", false);
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: sim\r\nContent-Length: {}\r\n\r\n{body}",
            body.len()
        );
        open.write_all(request.as_bytes()).await.unwrap();
        eventually("the call to arrive", || async { sim.in_flight() == 1 }).await;

        sim.set_ready(false);
        let mut rest = Vec::new();
        let _ = timeout(WAIT, open.read_to_end(&mut rest)).await.unwrap();
        assert_eq!(String::from_utf8_lossy(&rest), "");
        sim.set_ready(true);
    }
    assert_eq!(sim.cancelled(), 0);
}

#[tokio::test]
async fn an_open_events_stream_ends_when_the_fake_stops_or_is_dropped() {
    // The stream holds what it needs to recover a slow reader; that must not
    // keep the fake alive nor leave the reader waiting for ever.
    for stop_it in [true, false] {
        let sim = FakeLlamaSwap::start(options(&["m"], 1)).await;
        let mut events = Blocks::new(get(&sim, "/api/events").await);
        // Read what opening sends: the stream is established and idle.
        for _ in 0..5 {
            assert!(events.next().await.is_ok());
        }
        let stopped = Instant::now();
        if stop_it {
            sim.stop().await;
        } else {
            drop(sim);
        }
        // The client gives up on its own after `WAIT` (which also ends the
        // stream, as `Broken`), so what shows the fake closed it is how soon.
        let (rest, end) = events.all().await;
        assert!(rest.is_empty(), "{rest:?}");
        assert!(matches!(end, End::Broken | End::Complete));
        assert!(
            stopped.elapsed() < Duration::from_millis(1000),
            "stop_it={stop_it}: {:?}",
            stopped.elapsed()
        );
    }
}

#[tokio::test]
async fn instances_are_independent_and_release_everything() {
    let first = FakeLlamaSwap::start(options(&["m"], 1)).await;
    let second = FakeLlamaSwap::start(options(&["m"], 1)).await;
    assert_ne!(first.url(), second.url());
    assert!(first.url().starts_with("http://127.0.0.1:"));

    post(&first, "/v1/chat/completions", &body("m", false)).await;
    assert_eq!(first.requests().len(), 1);
    assert!(second.requests().is_empty());
    assert_eq!(running(&second).await, json!({"running": []}));
    post(&first, "/api/models/pause", "").await;
    assert!(first.is_paused() && !second.is_paused());

    // `stop` returns when everything is gone: the port refuses at once and
    // an open connection is closed.
    let mut open = TcpStream::connect(address(&second)).await.unwrap();
    let address_after_stop = address(&second);
    second.stop().await;
    assert!(TcpStream::connect(&address_after_stop).await.is_err());
    let mut rest = Vec::new();
    let _ = timeout(WAIT, open.read_to_end(&mut rest)).await.unwrap();
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));

    // Dropping does the same, a moment later (the runtime has to run the
    // cancellation).
    let address_after_drop = address(&first);
    let mut open = TcpStream::connect(&address_after_drop).await.unwrap();
    drop(first);
    eventually("the port to be released", || async {
        TcpStream::connect(&address_after_drop).await.is_err()
    })
    .await;
    let mut rest = Vec::new();
    let _ = timeout(WAIT, open.read_to_end(&mut rest)).await.unwrap();
    assert!(rest.is_empty(), "{:?}", String::from_utf8_lossy(&rest));
}
