//! A whole gateway on loopback for the tests: the client API over HTTP, the
//! agent link over WebSocket, a wake sender that only remembers, a database in
//! a temporary directory.

// Each test binary uses its own part of this.
#![allow(dead_code)]

pub mod machine;

use std::future::Future;
use std::io;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use axum::body::to_bytes;
use axum::extract::Request;
use axum::http::{HeaderMap, Uri};
use axum::middleware::{self, Next};
use axum::response::Response;
use bytes::Bytes;
use deceneo_gateway::agent_link::{LinkOptions, PeerIdentity, agent_router};
use deceneo_gateway::api::{ApiContext, ApiOptions, client_router};
use deceneo_gateway::proxy::{NodeKeys, node_client};
use deceneo_gateway::routing::{NodePhase, NodeView};
use deceneo_gateway::scheduler::{
    CallRequest, SchedulerDeps, SchedulerHandle, SchedulerOptions, Ticket, WaitState,
};
use deceneo_gateway::store::{CallRecord, Outcome, Store};
use deceneo_gateway::wol::WakeSender;
use deceneo_proto::{
    ClientId, Clock, GatewayConfig, GatewayMessage, MacAddr, ModelId, NodeId, PROTOCOL_VERSION,
    SystemClock, TrafficClass, Welcome,
};
use deceneo_sim::{FakeLlamaSwap, FakeOptions, trusting};
use futures_util::stream::SplitSink;
use futures_util::{SinkExt, StreamExt};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout, timeout_at};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::client::IntoClientRequest;
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

/// No wait in a test is longer than this.
pub const WAIT: Duration = Duration::from_secs(2);

pub async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(WAIT, future).await.expect("timed out")
}

/// Waits until `check` holds.
pub async fn eventually<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    let deadline = Instant::now() + WAIT;
    while !check().await {
        assert!(Instant::now() < deadline, "never happened: {what}");
        sleep(Duration::from_millis(2)).await;
    }
}

pub fn node_id(id: &str) -> NodeId {
    NodeId::new(id).unwrap()
}

pub fn node_keys(keys: &[(&str, &str)]) -> NodeKeys {
    let keys = keys
        .iter()
        .map(|(node, key)| (node_id(node), (*key).to_owned()));
    NodeKeys::new(keys).unwrap()
}

pub fn model_id(id: &str) -> ModelId {
    ModelId::new(id).unwrap()
}

struct TempDir(PathBuf);

impl TempDir {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "deceneo-calls-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Remembers the packets it is asked to send.
#[derive(Default)]
pub struct FakeWake(Mutex<Vec<MacAddr>>);

impl WakeSender for FakeWake {
    fn send(&self, mac: MacAddr) -> io::Result<()> {
        self.0.lock().unwrap().push(mac);
        Ok(())
    }
}

impl FakeWake {
    pub fn count(&self) -> usize {
        self.0.lock().unwrap().len()
    }
}

// The configuration.

pub fn sha256_hex(text: &str) -> String {
    Sha256::digest(text)
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

fn client(id: &str, class: &str) -> Value {
    json!({"id": id, "class": class, "key_sha256": sha256_hex(&format!("key-{id}"))})
}

/// Clients `alice` (interactive), `agent`, `batch`, `system`, `dora` (only
/// model-b), `carl` (disabled), each with the key `key-<id>`; two models on
/// every node, `model-a` with three names and `model-b` with two.
pub fn config(nodes: &[(&str, String)]) -> Value {
    let mut dora = client("dora", "interactive");
    dora["allowed_models"] = json!(["model-b"]);
    let mut carl = client("carl", "interactive");
    carl["enabled"] = json!(false);
    let nodes: Vec<Value> = nodes
        .iter()
        .enumerate()
        .map(|(index, (id, url))| {
            json!({
                "id": id,
                "mac": format!("aa:bb:cc:dd:ee:{index:02x}"),
                "address": format!("203.0.113.{}", index + 1),
                "llama_swap_url": url,
                "models": ["model-a", "model-b"],
            })
        })
        .collect();
    json!({
        "clients": [
            client("alice", "interactive"),
            client("agent", "agent"),
            client("batch", "batch"),
            client("system", "system"),
            dora,
            carl,
        ],
        "models": [
            {"id": "model-a", "upstream": "gufo/model-a"},
            {"id": "model-b"},
        ],
        "aliases": {
            "smart": {"model": "model-a"},
            "smart-fast": {"model": "model-a", "send_as": "gufo/model-a:fast"},
            "small": {"model": "model-b"},
        },
        "nodes": nodes,
        "policy": {},
    })
}

/// The engine that goes with [`config`].
pub fn engine_options() -> FakeOptions {
    FakeOptions {
        models: vec!["gufo/model-a".to_owned(), "model-b".to_owned()],
        aliases: [("gufo/model-a:fast".to_owned(), "gufo/model-a".to_owned())].into(),
        tokens: 3,
        ..FakeOptions::default()
    }
}

pub async fn engine() -> FakeLlamaSwap {
    FakeLlamaSwap::start(engine_options()).await
}

// The gateway.

pub struct Setup {
    pub config: Value,
    pub api: ApiOptions,
    pub scheduler: SchedulerOptions,
    pub clock: Arc<dyn Clock>,
    pub node_keys: NodeKeys,
}

impl Setup {
    pub fn new(config: Value) -> Self {
        Self {
            config,
            api: ApiOptions {
                commit_stream_after: WAIT,
                status_interval: WAIT,
                ..ApiOptions::default()
            },
            scheduler: SchedulerOptions {
                tick: Duration::from_millis(5),
                failure_pause: Duration::from_millis(30),
                ..SchedulerOptions::default()
            },
            clock: Arc::new(SystemClock),
            node_keys: NodeKeys::default(),
        }
    }

    pub async fn start(self) -> Gateway {
        let dir = TempDir::new();
        let db = dir.0.join("deceneo.db");
        let store = Store::open(&db).unwrap();
        self.start_with(store, dir).await
    }

    async fn start_with(self, store: Store, dir: TempDir) -> Gateway {
        let wake = Arc::new(FakeWake::default());
        let scheduler = SchedulerHandle::start(
            serde_json::from_value(self.config).unwrap(),
            SchedulerDeps {
                store: store.clone(),
                wake: wake.clone(),
                clock: self.clock.clone(),
            },
            self.scheduler,
        )
        .await
        .unwrap();
        let context = ApiContext {
            scheduler: scheduler.clone(),
            config: scheduler.config(),
            http: node_client(trusting(&[])).unwrap(),
            node_keys: self.node_keys,
            options: self.api,
            clock: self.clock,
        };
        let api = client_router(context.clone());
        let welcome = Welcome {
            heartbeat_s: 10,
            telemetry_s: 30,
            idle_timeout_s: 900,
            orphan_timeout_s: 1800,
        };
        let agents = agent_router(
            scheduler.link_events(),
            watch::channel(welcome.clone()).1,
            LinkOptions::production(&welcome),
        )
        .layer(middleware::from_fn(identify));
        let (api, api_server) = serve(api).await;
        let (agents, agent_server) = serve(agents).await;
        Gateway {
            url: format!("http://{api}"),
            scheduler,
            store,
            wake,
            http: http_client(),
            context,
            agents,
            dir: Some(dir),
            servers: [api_server, agent_server],
        }
    }
}

async fn identify(mut request: Request, next: Next) -> Response {
    let identity = request.headers()["x-test-identity"].to_str().unwrap();
    let identity = PeerIdentity(node_id(identity));
    request.extensions_mut().insert(identity);
    next.run(request).await
}

async fn serve(app: axum::Router) -> (SocketAddr, JoinHandle<()>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });
    (addr, server)
}

pub struct Gateway {
    pub url: String,
    pub scheduler: SchedulerHandle,
    pub store: Store,
    pub wake: Arc<FakeWake>,
    /// The clients' side.
    pub http: reqwest::Client,
    context: ApiContext,
    agents: SocketAddr,
    dir: Option<TempDir>,
    servers: [JoinHandle<()>; 2],
}

impl Drop for Gateway {
    fn drop(&mut self) {
        for server in &self.servers {
            server.abort();
        }
    }
}

pub const CHAT: &str = "/v1/chat/completions";
pub const MESSAGES: &str = "/v1/messages";

impl Gateway {
    pub fn db(&self) -> PathBuf {
        self.dir.as_ref().unwrap().0.join("deceneo.db")
    }

    /// Stops this gateway and starts another on the same database.
    pub async fn restart(mut self, setup: Setup) -> Gateway {
        let dir = self.dir.take().unwrap();
        let store = self.store.clone();
        drop(self);
        setup.start_with(store, dir).await
    }

    /// The API again, to serve it in another way.
    pub fn client_router(&self) -> axum::Router {
        client_router(self.context.clone())
    }

    pub fn post(&self, path: &str, client: &str, body: impl ToString) -> reqwest::RequestBuilder {
        self.http
            .post(format!("{}{path}", self.url))
            .bearer_auth(format!("key-{client}"))
            .header("content-type", "application/json")
            .body(body.to_string())
    }

    /// A call that is served in the background. Whoever waits for it sets the
    /// limit: what the test does in the meantime does not count.
    pub fn spawn(&self, path: &str, client: &str, body: impl ToString) -> JoinHandle<Answer> {
        let request = self.post(path, client, body);
        tokio::spawn(Answer::read(request))
    }

    /// Submits a call without the API.
    pub async fn submit(&self, client: &str, class: TrafficClass, model: &str) -> Ticket {
        self.scheduler
            .submit(request(client, class, model))
            .await
            .unwrap()
    }

    /// The connection of an agent that has said hello and reads nothing.
    pub async fn connect(&self, node: &str, boot_id: &str) -> Socket {
        let mut request = format!("ws://{}/agent/v1", self.agents)
            .into_client_request()
            .unwrap();
        request
            .headers_mut()
            .insert("x-test-identity", node.parse().unwrap());
        let (mut socket, _) = tokio_tungstenite::connect_async(request).await.unwrap();
        let hello = json!({
            "type": "hello",
            "protocol_version": PROTOCOL_VERSION,
            "node_id": node,
            "boot_id": boot_id,
            "agent_version": "0.1.0",
            "hostname": node,
        });
        let hello = Frame::text(hello.to_string());
        socket.send(hello).await.unwrap();
        socket
    }

    /// An agent that has just connected and said nothing else.
    pub async fn agent(&self, node: &str, boot_id: &str) -> Agent {
        let (sink, mut frames) = self.connect(node, boot_id).await.split();
        let (received_tx, received) = mpsc::unbounded_channel();
        let reader = tokio::spawn(async move {
            while let Some(Ok(frame)) = frames.next().await {
                let message = match frame {
                    Frame::Text(text) => {
                        FromGateway::Message(serde_json::from_str(text.as_str()).unwrap())
                    }
                    Frame::Close(Some(frame)) => FromGateway::Closed(frame.code.into()),
                    _ => continue,
                };
                let _ = received_tx.send(message);
            }
        });
        let mut agent = Agent {
            sink,
            received,
            reader,
        };
        match within(agent.received.recv()).await {
            Some(FromGateway::Message(GatewayMessage::Welcome(_))) => agent,
            other => panic!("no welcome: {other:?}"),
        }
    }

    /// An agent whose node is ready for calls, with nothing loaded.
    pub async fn online(&self, node: &str, boot_id: &str) -> Agent {
        let mut agent = self.agent(node, boot_id).await;
        agent.inference(true, &[]).await;
        self.until_ready(node).await;
        agent
    }

    pub async fn node(&self, node: &str) -> NodeView {
        let snapshot = self.scheduler.snapshot().await;
        let node = node_id(node);
        let view = snapshot.nodes.into_iter().find(|view| view.id == node);
        view.expect("no such node")
    }

    pub async fn until_ready(&self, node: &str) {
        eventually("the node is ready", || async {
            let node = self.node(node).await;
            node.phase == NodePhase::Online && node.ready
        })
        .await;
    }

    /// The gateway knows that the node has a model loaded.
    pub async fn until_loaded(&self, node: &str) {
        eventually("a model is loaded", || async {
            self.node(node).await.loaded.is_some()
        })
        .await;
    }

    pub async fn until_phase(&self, node: &str, phase: NodePhase) {
        eventually(&format!("{node} is {phase:?}"), || async {
            self.node(node).await.phase == phase
        })
        .await;
    }

    pub async fn until_waiting(&self, count: usize) {
        eventually(&format!("{count} calls wait"), || async {
            self.scheduler.snapshot().await.waiting.len() == count
        })
        .await;
    }

    pub async fn until_active(&self, count: usize) {
        eventually(&format!("{count} calls are running"), || async {
            self.scheduler.snapshot().await.active.len() == count
        })
        .await;
    }

    pub async fn until_wol(&self, count: usize) {
        eventually(&format!("{count} packets sent"), || async {
            self.wake.count() >= count
        })
        .await;
    }

    /// The rows of all calls, oldest first, once none is pending.
    pub async fn records(&self) -> Vec<CallRecord> {
        let deadline = Instant::now() + WAIT;
        loop {
            let mut records = self.store.recent_calls(10_000).await.unwrap();
            if records.iter().all(|call| call.outcome != Outcome::Pending) {
                records.reverse();
                return records;
            }
            assert!(Instant::now() < deadline, "still pending: {records:?}");
            sleep(Duration::from_millis(2)).await;
        }
    }

    /// The row of the only call.
    pub async fn record(&self) -> CallRecord {
        let mut records = self.records().await;
        assert_eq!(records.len(), 1, "{records:?}");
        records.remove(0)
    }

    pub async fn replace_config(&self, config: Value) {
        let config: GatewayConfig = serde_json::from_value(config).unwrap();
        self.scheduler.replace_config(config).await.unwrap();
    }
}

pub fn request(client: &str, class: TrafficClass, model: &str) -> CallRequest {
    static NEXT: AtomicUsize = AtomicUsize::new(0);
    CallRequest {
        id: format!("call-{}", NEXT.fetch_add(1, Ordering::Relaxed)),
        client: ClientId::new(client).unwrap(),
        key_sha256: sha256_hex(&format!("key-{client}")),
        class,
        model: model_id(model),
        requested: model.to_owned(),
        path: CHAT.to_owned(),
        received_at: SystemClock.now(),
    }
}

/// The next state of the call that `wanted` accepts.
pub async fn state(ticket: &mut Ticket, wanted: impl Fn(&WaitState) -> bool) -> WaitState {
    within(async {
        loop {
            let state = ticket.next().await.expect("the scheduler has stopped");
            if wanted(&state) {
                return state;
            }
        }
    })
    .await
}

pub async fn go(ticket: &mut Ticket) -> NodeId {
    match state(ticket, |state| {
        matches!(state, WaitState::Go { .. } | WaitState::Failed(_))
    })
    .await
    {
        WaitState::Go { node, .. } => node,
        other => panic!("{other:?}"),
    }
}

// The agent.

#[derive(Debug)]
pub enum FromGateway {
    Message(GatewayMessage),
    Closed(u16),
}

pub type Socket = WebSocketStream<MaybeTlsStream<TcpStream>>;

pub struct Agent {
    sink: SplitSink<Socket, Frame>,
    pub received: mpsc::UnboundedReceiver<FromGateway>,
    reader: JoinHandle<()>,
}

impl Drop for Agent {
    fn drop(&mut self) {
        // Both halves go: the connection closes.
        self.reader.abort();
    }
}

impl Agent {
    pub async fn send(&mut self, message: Value) {
        let frame = Frame::text(message.to_string());
        self.sink.send(frame).await.unwrap();
    }

    pub async fn inference(&mut self, ready: bool, loaded: &[&str]) {
        let models: Vec<Value> = loaded
            .iter()
            .map(|name| json!({"name": name, "state": "ready"}))
            .collect();
        self.send(json!({
            "type": "inference", "ready": ready, "models": models, "in_flight": 0,
        }))
        .await;
    }

    pub async fn shutting_down(&mut self) {
        self.send(json!({"type": "shutting_down", "reason": "idle"}))
            .await;
    }

    pub async fn next(&mut self) -> FromGateway {
        within(self.received.recv()).await.expect("connection over")
    }

    /// The agent is gone and its connection is not: what the gateway writes to
    /// it is lost, and nothing says so.
    pub async fn vanish(&mut self) {
        self.reader.abort();
        let _ = (&mut self.reader).await;
    }
}

// The client.

/// For plain HTTP.
pub fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .no_proxy()
        .tls_backend_preconfigured(trusting(&[]))
        .build()
        .unwrap()
}

/// An answer read to its end.
#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    pub headers: HeaderMap,
    pub body: String,
    /// The body ended as it should, not with a broken connection.
    pub complete: bool,
}

impl Answer {
    pub async fn of(request: reqwest::RequestBuilder) -> Self {
        within(Self::read(request)).await
    }

    async fn read(request: reqwest::RequestBuilder) -> Self {
        let mut response = request.send().await.unwrap();
        let mut body = Vec::new();
        let complete = loop {
            match response.chunk().await {
                Ok(Some(chunk)) => body.extend_from_slice(&chunk),
                Ok(None) => break true,
                Err(_) => break false,
            }
        };
        Self {
            status: response.status().as_u16(),
            headers: response.headers().clone(),
            body: String::from_utf8(body).unwrap(),
            complete,
        }
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }

    /// The states in the comments of the gateway, in order.
    pub fn states(&self) -> Vec<String> {
        let comments = self.body.lines();
        comments
            .filter_map(|line| line.strip_prefix(": deceneo "))
            .map(|data| {
                let data: Value = serde_json::from_str(data).unwrap();
                data["state"].as_str().unwrap().to_owned()
            })
            .collect()
    }

    /// The body without the comments of the gateway.
    pub fn content(&self) -> String {
        self.body
            .split_inclusive("\n\n")
            .filter(|event| !event.starts_with(": deceneo "))
            .collect()
    }
}

/// Reads until `text` has arrived. The comments of the gateway can go on for
/// ever: the time limit is for all of it.
pub async fn read_until(response: &mut reqwest::Response, text: &str) -> String {
    let deadline = Instant::now() + WAIT;
    let mut body = String::new();
    while !body.contains(text) {
        let chunk = timeout_at(deadline.into(), response.chunk()).await;
        let chunk = chunk.unwrap_or_else(|_| panic!("still no {text:?}: {body}"));
        let chunk = chunk.unwrap();
        let chunk = chunk.unwrap_or_else(|| panic!("over without {text:?}: {body}"));
        body.push_str(std::str::from_utf8(&chunk).unwrap());
    }
    body
}

/// What the engine answers without a gateway in between.
pub async fn direct(engine: &FakeLlamaSwap, path: &str, body: impl ToString) -> Answer {
    let request = http_client()
        .post(format!("{}{path}", engine.url()))
        .body(body.to_string());
    Answer::of(request).await
}

// An engine that does what a test tells it.

#[derive(Debug, Clone)]
pub struct Received {
    pub uri: Uri,
    pub headers: HeaderMap,
    pub body: Bytes,
}

pub struct ScriptedEngine {
    pub url: String,
    received: Arc<Mutex<Vec<Received>>>,
    server: JoinHandle<()>,
}

impl ScriptedEngine {
    /// `answer` is given the number of the request, from 0.
    pub async fn start(answer: impl Fn(usize) -> Response + Clone + Send + Sync + 'static) -> Self {
        let received = Arc::new(Mutex::new(Vec::new()));
        let requests: Arc<Mutex<Vec<Received>>> = received.clone();
        let app = axum::Router::new().fallback(move |request: Request| {
            let (requests, answer) = (requests.clone(), answer.clone());
            async move {
                let (head, body) = request.into_parts();
                let body = to_bytes(body, usize::MAX).await.unwrap();
                let number = {
                    let mut requests = requests.lock().unwrap();
                    requests.push(Received {
                        uri: head.uri,
                        headers: head.headers,
                        body,
                    });
                    requests.len() - 1
                };
                answer(number)
            }
        });
        let (addr, server) = serve(app).await;
        Self {
            url: format!("http://{addr}"),
            received,
            server,
        }
    }

    pub fn received(&self) -> Vec<Received> {
        self.received.lock().unwrap().clone()
    }
}

impl Drop for ScriptedEngine {
    fn drop(&mut self) {
        self.server.abort();
    }
}

/// An event stream that sends its headers and `first`, if there is any, and
/// then nothing more, for ever.
pub fn hanging(first: Option<&'static str>) -> Response {
    let start = futures_util::stream::iter(first.map(Ok::<_, io::Error>));
    let body = axum::body::Body::from_stream(start.chain(futures_util::stream::pending()));
    let mut response = Response::new(body);
    response
        .headers_mut()
        .insert("content-type", "text/event-stream".parse().unwrap());
    response
}
