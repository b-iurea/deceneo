//! What the tests of the agent share.

// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use base64::Engine as _;
use base64::engine::general_purpose::STANDARD;
use deceneo_agent::clock::Clocks;
use deceneo_agent::power::Power;
use deceneo_agent::settings::Settings;
use deceneo_agent::watchdog::Watchdog;
use deceneo_proto::{
    Action, AgentMessage, Clock, Command, CommandUpdate, GatewayMessage, InferenceState, NodeId,
    Service, SignedCommand, SystemClock, UnixMs, sign,
};
use deceneo_sim::{FakeLlamaSwap, FakeOptions};
use ed25519_dalek::SigningKey;
use futures_util::{SinkExt, StreamExt};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{broadcast, mpsc};
use tokio::task::JoinHandle;
use tokio::time::{sleep, timeout};
use tokio_tungstenite::tungstenite::Message as Frame;
use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::{WebSocketStream, accept_hdr_async};
use tokio_util::sync::CancellationToken;

pub fn node_id() -> NodeId {
    NodeId::new("node-b").unwrap()
}

/// The operator's key.
pub fn signing_key() -> SigningKey {
    SigningKey::from_bytes(&[7; 32])
}

/// A directory of its own, removed at the end.
pub struct TempDir(PathBuf);

impl TempDir {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let dir = std::env::temp_dir().join(format!(
            "deceneo-agent-test-{}-{}",
            std::process::id(),
            NEXT.fetch_add(1, Ordering::Relaxed)
        ));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn path(&self) -> &Path {
        &self.0
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

type Hook = Box<dyn Fn() + Send>;

#[derive(Default)]
struct PowerState {
    clock_unsynced: bool,
    power_offs: usize,
    restarts: usize,
    /// How many of the next calls of `power_off` fail.
    failures: usize,
    on_clock: Option<Hook>,
    on_power_off: Option<Hook>,
    on_restart: Option<Hook>,
}

/// A machine that only remembers what it was asked.
#[derive(Default)]
pub struct FakePower(Mutex<PowerState>);

impl FakePower {
    pub fn set_clock_synced(&self, synced: bool) {
        self.0.lock().unwrap().clock_unsynced = !synced;
    }

    /// The next `count` calls of `power_off` fail.
    pub fn fail_power_offs(&self, count: usize) {
        self.0.lock().unwrap().failures = count;
    }

    /// Runs `hook` when it is asked about the clock, which is while a command
    /// is being decided on.
    pub fn on_clock(&self, hook: impl Fn() + Send + 'static) {
        self.0.lock().unwrap().on_clock = Some(Box::new(hook));
    }

    /// Runs `hook` inside `power_off`, before it returns.
    pub fn on_power_off(&self, hook: impl Fn() + Send + 'static) {
        self.0.lock().unwrap().on_power_off = Some(Box::new(hook));
    }

    /// Runs `hook` inside `restart_service`, before it returns.
    pub fn on_restart(&self, hook: impl Fn() + Send + 'static) {
        self.0.lock().unwrap().on_restart = Some(Box::new(hook));
    }

    /// How many times it was powered off, failures included.
    pub fn power_offs(&self) -> usize {
        self.0.lock().unwrap().power_offs
    }

    pub fn restarts(&self) -> usize {
        self.0.lock().unwrap().restarts
    }
}

impl Power for FakePower {
    fn power_off(&self) -> io::Result<()> {
        let mut state = self.0.lock().unwrap();
        if let Some(hook) = &state.on_power_off {
            hook();
        }
        state.power_offs += 1;
        if state.failures > 0 {
            state.failures -= 1;
            return Err(io::Error::other("a package is being upgraded"));
        }
        Ok(())
    }

    fn restart_service(&self, service: Service) -> io::Result<()> {
        assert_eq!(service, Service::LlamaSwap);
        let mut state = self.0.lock().unwrap();
        if let Some(hook) = &state.on_restart {
            hook();
        }
        state.restarts += 1;
        Ok(())
    }

    fn clock_synced(&self) -> bool {
        let state = self.0.lock().unwrap();
        if let Some(hook) = &state.on_clock {
            hook();
        }
        !state.clock_unsynced
    }
}

/// The files the agent reads, with the values of node B.
pub struct FakeNode(TempDir);

impl FakeNode {
    pub fn new() -> Self {
        let node = Self(TempDir::new());
        for (path, text) in [
            ("sys/class/hwmon/hwmon4/name", "k10temp"),
            ("sys/class/hwmon/hwmon4/temp1_input", "47125"),
            ("sys/class/hwmon/hwmon4/temp1_label", "Tctl"),
            ("sys/class/hwmon/hwmon6/name", "amdgpu"),
            ("sys/class/hwmon/hwmon6/temp1_input", "37000"),
            ("sys/class/hwmon/hwmon6/temp1_label", "edge"),
            ("sys/class/hwmon/hwmon6/power1_average", "31560000"),
            ("sys/class/hwmon/hwmon6/power1_input", "30000000"),
            ("sys/class/hwmon/hwmon6/power1_label", "PPT"),
            ("sys/class/drm/card1/device/gpu_busy_percent", "0"),
            ("sys/class/drm/version", "drm 1.1.0 20060810"),
            ("sys/class/dmi/id/board_vendor", "Default string"),
            ("sys/class/dmi/id/board_name", "Default string"),
            ("sys/class/dmi/id/bios_version", "1.23"),
            ("sys/class/dmi/id/bios_date", "12/10/2026"),
            ("sys/class/net/enp1s0/device/power/wakeup", "enabled"),
            ("sys/class/net/eno1/device/power/wakeup", "disabled"),
            ("sys/class/net/vpn0/mtu", "1280"),
            ("proc/uptime", "1234.56 9876.54"),
            ("proc/sys/kernel/osrelease", "7.0.0-56-generic"),
            ("proc/sys/kernel/hostname", "node-a.example"),
            ("proc/stat", "cpu  100 0 100 800 0 0 0 0 0 0"),
            (
                "proc/meminfo",
                "MemTotal:       131072000 kB\nMemFree:  5 kB\nMemAvailable:   100000000 kB",
            ),
            ("proc/mounts", "/dev/nvme1n1p2 / ext4 rw,relatime 0 0"),
            ("boot_id", "5a3c1f0e-0000-4000-8000-000000000001"),
            (
                "os-release",
                "NAME=\"Ubuntu\"\nPRETTY_NAME=\"Ubuntu 26.04.1 LTS\"\nID=ubuntu",
            ),
        ] {
            node.write(path, &format!("{text}\n"));
        }
        node
    }

    pub fn dir(&self) -> &Path {
        self.0.path()
    }

    pub fn sysfs(&self) -> PathBuf {
        self.dir().join("sys")
    }

    pub fn proc(&self) -> PathBuf {
        self.dir().join("proc")
    }

    pub fn os_release(&self) -> PathBuf {
        self.dir().join("os-release")
    }

    pub fn write(&self, path: &str, text: &str) {
        let path = self.dir().join(path);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(path, text).unwrap();
    }

    pub fn remove(&self, path: &str) {
        let path = self.dir().join(path);
        if path.is_dir() {
            std::fs::remove_dir_all(path).unwrap();
        } else {
            std::fs::remove_file(path).unwrap();
        }
    }

    pub fn set_wake_on_lan(&self, enabled: bool) {
        let text = if enabled { "enabled\n" } else { "disabled\n" };
        self.write("sys/class/net/enp1s0/device/power/wakeup", text);
    }
}

/// No wait in a test is longer than this.
pub const WAIT: Duration = Duration::from_secs(2);

pub async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    match timeout(WAIT, future).await {
        Ok(value) => value,
        Err(_) => panic!("never happened: {what}"),
    }
}

/// Waits until `check` holds.
pub async fn eventually(what: &str, mut check: impl FnMut() -> bool) {
    within(what, async {
        while !check() {
            sleep(Duration::from_millis(2)).await;
        }
    })
    .await;
}

/// Settings for a node whose files are `node` and whose waits are short. The
/// long ones (idle, orphan, grace, restart) do not run out in a test unless it
/// shortens them.
pub fn settings(node: &FakeNode, llama_swap_url: &str) -> Settings {
    Settings::parse(&settings_text(node, llama_swap_url)).unwrap()
}

/// The same, as in the file.
pub fn settings_text(node: &FakeNode, llama_swap_url: &str) -> String {
    format!(
        r#"
node_id = "node-b"
gateway_url = "ws://127.0.0.1:1"
llama_swap_url = "{llama_swap_url}"
lan_interface = "enp1s0"
state_dir = "{dir}/state"
sysfs_root = "{dir}/sys"
proc_root = "{dir}/proc"
boot_id_path = "{dir}/boot_id"
os_release_path = "{dir}/os-release"
command_keys = {{ operator = "{key}" }}

[llama_swap_unit]
name = "llama-swap.service"

[timings]
heartbeat_ms = 1000
telemetry_ms = 1000
idle_timeout_ms = 600000
orphan_timeout_ms = 600000
settle_ms = 20
power_off_grace_ms = 600000
snapshot_refresh_ms = 600000
request_timeout_ms = 1000
pause_timeout_ms = 1000
llama_swap_retry_ms = 10
llama_swap_restart_ms = 600000
link_timeout_ms = 1000
backoff_min_ms = 10
backoff_max_ms = 40
tick_ms = 5
"#,
        dir = node.dir().display(),
        key = STANDARD.encode(signing_key().verifying_key().as_bytes()),
    )
}

/// A llama-swap with one model, whose answers take `duration` (at least a
/// millisecond: a token).
pub async fn llama_swap(duration: Duration) -> FakeLlamaSwap {
    FakeLlamaSwap::start(FakeOptions {
        models: vec![MODEL.to_owned()],
        tokens: 1,
        token_delay: duration,
        ..FakeOptions::default()
    })
    .await
}

/// As llama-swap calls it: not a Deceneo id.
pub const MODEL: &str = "gufo/qwen4-35b-a3b";

/// A call that has been sent to llama-swap. Dropping it closes the connection.
pub struct Call(TcpStream);

impl Call {
    /// Sends it and returns when llama-swap is serving it.
    pub async fn start(sim: &FakeLlamaSwap) -> Self {
        let before = sim.requests().len();
        let call = Self::send(sim).await;
        eventually("the call to arrive", || sim.requests().len() > before).await;
        call
    }

    async fn send(sim: &FakeLlamaSwap) -> Self {
        let address = sim.url().strip_prefix("http://").unwrap().to_owned();
        let mut stream = TcpStream::connect(&address).await.unwrap();
        let body = format!("{{\"model\":\"{MODEL}\",\"messages\":[]}}");
        let request = format!(
            "POST /v1/chat/completions HTTP/1.1\r\nHost: {address}\r\nConnection: close\r\n\
             Content-Length: {}\r\n\r\n{body}",
            body.len()
        );
        stream.write_all(request.as_bytes()).await.unwrap();
        Self(stream)
    }

    /// The whole answer, status line included.
    pub async fn answer(mut self) -> String {
        let mut text = String::new();
        within("the answer", self.0.read_to_string(&mut text))
            .await
            .unwrap();
        text
    }
}

/// The gateway's end of the link, played by the test. It checks nothing.
pub struct FakeGateway(TcpListener);

impl FakeGateway {
    pub async fn start() -> Self {
        Self(TcpListener::bind("127.0.0.1:0").await.unwrap())
    }

    /// Listens again where another one did.
    pub async fn start_at(address: SocketAddr) -> Self {
        Self(TcpListener::bind(address).await.unwrap())
    }

    pub fn address(&self) -> SocketAddr {
        self.0.local_addr().unwrap()
    }

    pub fn url(&self) -> String {
        format!("ws://{}", self.address())
    }

    /// The next connection, before anything is read from it.
    pub async fn connection(&self) -> Connection {
        let socket = self.socket().await;
        let (frames, incoming) = mpsc::unbounded_channel();
        let (outgoing, to_send) = mpsc::unbounded_channel();
        tokio::spawn(serve(socket, frames, to_send));
        Connection { incoming, outgoing }
    }

    /// The next connection, which nobody reads or answers.
    pub async fn socket(&self) -> WebSocketStream<TcpStream> {
        within("the agent to connect", async {
            let (stream, _) = self.0.accept().await.unwrap();
            let mut path = String::new();
            #[allow(clippy::result_large_err, reason = "the signature of tungstenite")]
            let socket = accept_hdr_async(stream, |request: &Request, response: Response| {
                path = request.uri().to_string();
                Ok(response)
            })
            .await
            .unwrap();
            assert_eq!(path, "/agent/v1");
            socket
        })
        .await
    }

    /// The next connection, after its `hello`.
    pub async fn agent(&self) -> Connection {
        let mut connection = self.connection().await;
        let AgentMessage::Hello(_) = connection.next().await else {
            panic!("the first message is not hello");
        };
        connection
    }
}

/// Reads and writes like the real gateway, whatever the test is doing, until
/// one of the two closes; then the connection is over at once.
async fn serve(
    mut socket: WebSocketStream<TcpStream>,
    frames: mpsc::UnboundedSender<String>,
    mut to_send: mpsc::UnboundedReceiver<Frame>,
) {
    loop {
        tokio::select! {
            frame = socket.next() => match frame {
                Some(Ok(Frame::Text(text))) => {
                    let _ = frames.send(text.to_string());
                }
                // The next reading answers a close, and ends.
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return,
            },
            frame = to_send.recv() => match frame {
                Some(frame) => {
                    let _ = socket.send(frame).await;
                }
                // The test has dropped its end.
                None => return,
            }
        }
    }
}

pub struct Connection {
    incoming: mpsc::UnboundedReceiver<String>,
    outgoing: mpsc::UnboundedSender<Frame>,
}

impl Connection {
    /// The next message of any kind; `None` when the connection is over.
    pub async fn any(&mut self) -> Option<AgentMessage> {
        let text = within("a message", self.incoming.recv()).await?;
        Some(serde_json::from_str(&text).unwrap())
    }

    /// The next message that is not a heartbeat or telemetry, which come at
    /// their own time.
    pub async fn next(&mut self) -> AgentMessage {
        self.next_or_end().await.expect("the agent closed")
    }

    /// Like `next`; `None` when the agent has closed.
    pub async fn next_or_end(&mut self) -> Option<AgentMessage> {
        within("a message that matters", async {
            loop {
                match self.any().await {
                    Some(AgentMessage::Heartbeat { .. } | AgentMessage::Telemetry(_)) => {}
                    other => return other,
                }
            }
        })
        .await
    }

    /// Skips what comes before an `Inference` that `wanted` accepts. Nothing
    /// but states may come before.
    pub async fn state(
        &mut self,
        what: &str,
        wanted: impl Fn(&InferenceState) -> bool,
    ) -> InferenceState {
        within(what, async {
            loop {
                match self.next().await {
                    AgentMessage::Inference(state) if wanted(&state) => return state,
                    AgentMessage::Inference(_) => {}
                    other => panic!("waiting for {what}: {other:?}"),
                }
            }
        })
        .await
    }

    pub async fn ready(&mut self) -> InferenceState {
        self.state("llama-swap to be ready", |state| state.ready)
            .await
    }

    /// Skips states up to the announcement of a shutdown: its reason.
    pub async fn shutting_down(&mut self) -> String {
        within("a shutdown", async {
            loop {
                match self.next().await {
                    AgentMessage::ShuttingDown { reason } => return reason,
                    AgentMessage::Inference(_) => {}
                    other => panic!("waiting for a shutdown: {other:?}"),
                }
            }
        })
        .await
    }

    /// Skips states up to the cancellation, and returns the state that must
    /// come right after it.
    pub async fn cancelled(&mut self) -> InferenceState {
        within("a cancellation", async {
            loop {
                match self.next().await {
                    AgentMessage::ShutdownCancelled => break,
                    AgentMessage::Inference(_) => {}
                    other => panic!("waiting for a cancellation: {other:?}"),
                }
            }
        })
        .await;
        match self.next().await {
            AgentMessage::Inference(state) => state,
            other => panic!("after the cancellation: {other:?}"),
        }
    }

    /// Skips states up to an update of a command.
    pub async fn update(&mut self) -> CommandUpdate {
        within("an update", async {
            loop {
                match self.next().await {
                    AgentMessage::CommandUpdate(update) => return update,
                    AgentMessage::Inference(_) => {}
                    other => panic!("waiting for an update: {other:?}"),
                }
            }
        })
        .await
    }

    /// Checks that nothing that matters arrives for `time`.
    pub async fn quiet_for(&mut self, time: Duration) {
        if let Ok(message) = timeout(time, self.next_or_end()).await {
            panic!("{message:?}");
        }
    }

    pub fn send(&self, message: &GatewayMessage) {
        self.send_text(serde_json::to_string(message).unwrap());
    }

    pub fn send_text(&self, text: String) {
        self.outgoing.send(Frame::text(text)).unwrap();
    }

    pub fn keep_awake(&self, until: UnixMs) {
        let reason = "a job is coming".to_owned();
        self.send(&GatewayMessage::KeepAwake { reason, until });
    }

    /// Waits until the agent has heard everything it was sent: it turns down a
    /// command that has expired, and does nothing else about it.
    pub async fn heard(&mut self) {
        let long_ago = UnixMs(SystemClock.now().0 - 3_600_000);
        let command = Command {
            command_id: "expired".to_owned(),
            node_id: node_id(),
            issued_at: long_ago,
            expires_at: long_ago,
            action: Action::CollectDiagnostics,
        };
        let command = sign(&command, "operator", &signing_key());
        self.send(&GatewayMessage::Command(command));
        assert_eq!(self.update().await.command_id, "expired");
    }

    /// Closes with `code` and waits until the agent has closed too.
    pub async fn close(mut self, code: u16) {
        let frame = CloseFrame {
            code: code.into(),
            reason: "bye".into(),
        };
        self.outgoing.send(Frame::Close(Some(frame))).unwrap();
        while self.any().await.is_some() {}
    }
}

/// An agent under test.
pub struct Agent {
    pub power: Arc<FakePower>,
    stop: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Agent {
    pub fn start(settings: &Settings) -> Self {
        Self::start_with(settings, Arc::default(), Clocks::system())
    }

    pub fn start_with(settings: &Settings, power: Arc<FakePower>, clocks: Clocks) -> Self {
        let stop = CancellationToken::new();
        let task = tokio::spawn(deceneo_agent::run(
            settings.clone(),
            power.clone(),
            clocks,
            Watchdog::disabled(),
            stop.clone(),
        ));
        Self { power, stop, task }
    }

    /// Asks it to stop, as SIGTERM does.
    pub fn ask_to_stop(&self) {
        self.stop.cancel();
    }

    /// Waits until it has stopped.
    pub async fn stopped(self) {
        within("the agent to stop", self.task)
            .await
            .unwrap()
            .unwrap();
    }

    pub async fn stop(self) {
        self.ask_to_stop();
        self.stopped().await;
    }
}

/// A signed command for this node, good for a minute.
pub fn signed_command(id: &str, action: Action) -> SignedCommand {
    let now = SystemClock.now();
    let command = Command {
        command_id: id.to_owned(),
        node_id: node_id(),
        issued_at: now,
        expires_at: UnixMs(now.0 + 60_000),
        action,
    };
    sign(&command, "operator", &signing_key())
}

pub fn shutdown_command(id: &str, force: bool) -> GatewayMessage {
    let reason = "maintenance".to_owned();
    GatewayMessage::Command(signed_command(id, Action::Shutdown { reason, force }))
}

/// What a [`ScriptedLlamaSwap`] does with a request.
#[derive(Debug, Clone, Copy)]
pub enum Reply {
    /// Answers with this status and body.
    Http(u16, &'static str),
    /// Answers 200 with this much of a body, which does not end.
    Unfinished(&'static str),
    /// Takes the request and says nothing.
    Silence,
    /// Closes the connection without a byte.
    HangUp,
}

/// What it answers, by path. Without a reply `/api/events` works: it begins
/// with a snapshot of `in_flight` and stays open.
#[derive(Debug, Clone)]
pub struct Script {
    pub events: Option<Reply>,
    /// Refuses a second stream of events while the first is open.
    pub one_stream: bool,
    pub in_flight: Vec<&'static str>,
    pub running: Reply,
    pub pause: Reply,
    pub resume: Reply,
}

impl Default for Script {
    fn default() -> Self {
        Self {
            events: None,
            one_stream: false,
            in_flight: Vec::new(),
            running: Reply::Http(200, r#"{"running":[]}"#),
            pause: Reply::Http(200, "{}"),
            resume: Reply::Http(200, "{}"),
        }
    }
}

struct Scripted {
    script: Script,
    /// The paths that were asked for.
    asked: Vec<String>,
    /// To the streams that are open; replaced to end them.
    events: broadcast::Sender<String>,
}

/// A llama-swap written by hand, for the ways to go wrong that the simulator
/// does not have.
#[derive(Clone)]
pub struct ScriptedLlamaSwap {
    pub url: String,
    state: Arc<Mutex<Scripted>>,
}

impl ScriptedLlamaSwap {
    pub async fn start(script: Script) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let url = format!("http://{}", listener.local_addr().unwrap());
        let state = Arc::new(Mutex::new(Scripted {
            script,
            asked: Vec::new(),
            events: broadcast::channel(16).0,
        }));
        let server = Self { url, state };
        let answering = server.clone();
        tokio::spawn(async move {
            loop {
                let (stream, _) = listener.accept().await.unwrap();
                tokio::spawn(answering.clone().answer(stream));
            }
        });
        server
    }

    pub fn change(&self, change: impl FnOnce(&mut Script)) {
        change(&mut self.state.lock().unwrap().script);
    }

    /// How many times `path` was asked for.
    pub fn asked(&self, path: &str) -> usize {
        let state = self.state.lock().unwrap();
        state.asked.iter().filter(|asked| *asked == path).count()
    }

    /// Announces a call on the open streams.
    pub fn call_arrives(&self, id: &str) {
        let data = format!(r#"{{\"operation\":\"upsert\",\"request\":{{\"id\":\"{id}\"}}}}"#);
        let _ = self.state.lock().unwrap().events.send(inflight(&data));
    }

    /// Ends the open streams.
    pub fn end_streams(&self) {
        self.state.lock().unwrap().events = broadcast::channel(16).0;
    }

    async fn answer(self, mut stream: TcpStream) {
        let mut request = [0; 1024];
        let length = stream.read(&mut request).await.unwrap_or(0);
        let request = String::from_utf8_lossy(&request[..length]).into_owned();
        let Some(path) = request.split(' ').nth(1) else {
            return;
        };
        let (reply, script, mut events) = {
            let mut state = self.state.lock().unwrap();
            state.asked.push(path.to_owned());
            let script = state.script.clone();
            let reply = match path {
                "/api/events" if script.one_stream && state.events.receiver_count() > 0 => {
                    Some(Reply::Http(503, ""))
                }
                "/api/events" => script.events,
                "/running" => Some(script.running),
                "/api/models/pause" => Some(script.pause),
                "/api/models/resume" => Some(script.resume),
                other => panic!("{other}"),
            };
            (reply, script, state.events.subscribe())
        };
        match reply {
            Some(Reply::HangUp) => {}
            Some(Reply::Silence) => std::future::pending().await,
            Some(Reply::Http(status, body)) => {
                let head = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all((head + body).as_bytes()).await;
            }
            Some(Reply::Unfinished(body)) => {
                let _ = stream
                    .write_all((STREAM.to_owned() + body).as_bytes())
                    .await;
                std::future::pending().await
            }
            None => {
                let ids: Vec<String> = script
                    .in_flight
                    .iter()
                    .map(|id| format!(r#"{{\"id\":\"{id}\"}}"#))
                    .collect();
                let snapshot = inflight(&format!(
                    r#"{{\"operation\":\"snapshot\",\"requests\":[{}]}}"#,
                    ids.join(",")
                ));
                let _ = stream
                    .write_all((STREAM.to_owned() + &snapshot).as_bytes())
                    .await;
                let mut rest = [0; 16];
                loop {
                    tokio::select! {
                        event = events.recv() => match event {
                            Ok(event) => {
                                let _ = stream.write_all(event.as_bytes()).await;
                            }
                            Err(_) => return,
                        },
                        // Nothing more is asked here: the agent has closed.
                        _ = stream.read(&mut rest) => return,
                    }
                }
            }
        }
    }
}

/// The headers of a body that goes on until the connection is closed.
const STREAM: &str = "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\n\r\n";

/// `data` is JSON inside a JSON string: its quotes are escaped.
fn inflight(data: &str) -> String {
    format!("event:message\ndata:{{\"type\":\"inflight\",\"data\":\"{data}\"}}\n\n")
}
