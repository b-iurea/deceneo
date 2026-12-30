//! A site: one gateway and its nodes, as they are at home, on loopback.
//!
//! The gateway and the agents are the real ones, started from their settings
//! files. Every connection is encrypted, with certificates of one internal
//! authority. What is not real is what cannot be: llama-swap, and the machine
//! a [`Node`] is, which goes on when a wake packet with its address arrives
//! and off when its agent asks for it.

// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicI64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use clap::Parser;
use deceneo_agent::clock::{Clocks, MonotonicClock};
use deceneo_agent::power::Power;
use deceneo_agent::watchdog::Watchdog;
use deceneo_ctl::Failure;
use deceneo_ctl::cli::Arguments;
use deceneo_gateway::wol::{UdpWakeSender, WakeSender};
use deceneo_gateway::{Addresses, Gateway};
use deceneo_proto::{Clock, MacAddr, Service, SystemClock, UnixMs};
use deceneo_sim::{Authority, FakeLlamaSwap, FakeOptions, TlsFront, Usage, WolListener, trusting};
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::{Notify, watch};
use tokio::task::{JoinHandle, JoinSet};
use tokio::time::{sleep, timeout};
use tokio_util::sync::CancellationToken;

/// How long a test waits for something before it gives up. On a quiet machine
/// a whole test takes much less.
pub const WAIT: Duration = Duration::from_secs(5);

pub async fn within<T>(what: &str, future: impl Future<Output = T>) -> T {
    match timeout(WAIT, future).await {
        Ok(value) => value,
        Err(_) => panic!("never happened: {what}"),
    }
}

/// Waits until `check` holds.
pub async fn eventually<F: Future<Output = bool>>(what: &str, mut check: impl FnMut() -> F) {
    within(what, async {
        while !check().await {
            sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
}

pub const TOKEN: &str = "sentinel-token-of-the-control-api";
pub const CHAT: &str = "/v1/chat/completions";
/// What the gateway tells the agents. Nobody waits for it: see
/// [`Node::let_pass_until_power_off`].
pub const IDLE: Duration = Duration::from_secs(600);
/// As llama-swap calls the model that clients call `smart`.
pub const UPSTREAM: &str = "gufo/qwen4-35b-a3b";

pub fn client_key(client: &str) -> String {
    format!("sentinel-key-of-{client}")
}

fn node_key(node: &str) -> String {
    format!("sentinel-llama-swap-key-of-{node}")
}

pub fn sha256_hex(text: &str) -> String {
    let hash = Sha256::digest(text);
    hash.iter().map(|byte| format!("{byte:02x}")).collect()
}

/// Files that go when the test ends.
struct Files(PathBuf);

impl Files {
    fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("deceneo-e2e-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    /// Everything only its owner can read: some of it is secret.
    fn write(&self, name: &str, text: &str) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.0.join(name);
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        path
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Where the agents find the gateway: an address that stays the same when the
/// gateway is started again, on another port.
struct Relay {
    address: SocketAddr,
    target: watch::Sender<Option<SocketAddr>>,
    accepted: Arc<AtomicUsize>,
    task: JoinHandle<()>,
}

impl Drop for Relay {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Relay {
    async fn start() -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let (target, latest) = watch::channel(None::<SocketAddr>);
        let accepted = Arc::new(AtomicUsize::new(0));
        let count = Arc::clone(&accepted);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((mut agent, _)) = listener.accept().await {
                count.fetch_add(1, Ordering::SeqCst);
                let target = *latest.borrow();
                connections.spawn(async move {
                    let Some(target) = target else { return };
                    if let Ok(mut gateway) = TcpStream::connect(target).await {
                        let _ = copy_bidirectional(&mut agent, &mut gateway).await;
                    }
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Self {
            address,
            target,
            accepted,
            task,
        }
    }
}

// The node.

/// A monotonic clock that a test can move forward.
struct JumpingClock {
    real: MonotonicClock,
    ahead_ms: AtomicI64,
}

impl Clock for JumpingClock {
    fn now(&self) -> UnixMs {
        UnixMs(self.real.now().0 + self.ahead_ms.load(Ordering::SeqCst))
    }
}

/// The switch of the machine, as its agent reaches it.
#[derive(Default)]
struct Switch {
    pressed: Notify,
    /// The machine takes its time to go off.
    held: AtomicBool,
    released: Notify,
    power_offs: AtomicUsize,
    restarts: AtomicUsize,
}

impl Power for Switch {
    fn power_off(&self) -> io::Result<()> {
        self.power_offs.fetch_add(1, Ordering::SeqCst);
        self.pressed.notify_one();
        Ok(())
    }

    fn restart_service(&self, service: Service) -> io::Result<()> {
        assert_eq!(service, Service::LlamaSwap);
        self.restarts.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    fn clock_synced(&self) -> bool {
        true
    }
}

/// What a node is made of. Can be changed before the site starts.
#[derive(Clone)]
pub struct NodeOptions {
    pub engine: FakeOptions,
    /// From the packet that wakes it to when its programs start. A test that wants to
    /// see it `waking` needs more than `commit_stream_after_ms`.
    pub boot_time: Duration,
    /// llama-swap answers as soon as the machine is on.
    pub engine_ready: bool,
}

impl Default for NodeOptions {
    fn default() -> Self {
        Self {
            engine: FakeOptions {
                models: vec![UPSTREAM.to_owned()],
                tokens: 3,
                ..FakeOptions::default()
            },
            boot_time: Duration::ZERO,
            engine_ready: true,
        }
    }
}

/// A machine with llama-swap and the agent on it. Off until it is woken.
pub struct Node {
    pub id: String,
    mac: MacAddr,
    /// Starts it without the gateway.
    button: UdpWakeSender,
    switch: Arc<Switch>,
    clock: Arc<JumpingClock>,
    engine: Arc<Mutex<Option<Arc<FakeLlamaSwap>>>>,
    /// Whether it is on, and how many times it has been started.
    state: watch::Receiver<(bool, usize)>,
    task: JoinHandle<()>,
}

impl Drop for Node {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Node {
    pub fn is_on(&self) -> bool {
        self.state.borrow().0
    }

    pub fn boots(&self) -> usize {
        self.state.borrow().1
    }

    pub fn power_offs(&self) -> usize {
        self.switch.power_offs.load(Ordering::SeqCst)
    }

    pub fn restarts(&self) -> usize {
        self.switch.restarts.load(Ordering::SeqCst)
    }

    /// The llama-swap of this boot. The machine must be on.
    pub fn engine(&self) -> Arc<FakeLlamaSwap> {
        self.engine
            .lock()
            .unwrap()
            .clone()
            .expect("the node is off")
    }

    /// `time` passes for the agent, at once.
    pub fn let_pass(&self, time: Duration) {
        let ms = i64::try_from(time.as_millis()).unwrap();
        self.clock.ahead_ms.fetch_add(ms, Ordering::SeqCst);
    }

    /// Time passes, much faster than it does, until the agent has asked for
    /// the machine to go off. In steps, because it counts from when it knows
    /// that the last call is over; small ones, because if the machine takes too
    /// long to obey the agent gives up. Returns how much has passed: more than
    /// it took, because the agent needs a moment too.
    pub async fn let_pass_until_power_off(&self) -> Duration {
        let before = self.power_offs();
        let from = self.clock.ahead_ms.load(Ordering::SeqCst);
        eventually("the agent switches the machine off", || async {
            let done = self.power_offs() > before;
            if !done {
                self.let_pass(IDLE / 20);
            }
            done
        })
        .await;
        let passed = self.clock.ahead_ms.load(Ordering::SeqCst) - from;
        Duration::from_millis(passed.unsigned_abs())
    }

    /// Only for a machine that nobody wants on: see [`Self::restart`].
    pub async fn until_off(&self) {
        let mut state = self.state.clone();
        within("the machine is off", state.wait_for(|(on, _)| !on))
            .await
            .unwrap();
    }

    /// Somebody presses the button of the machine, twice: off and on again.
    /// The gateway may want it on as well, and a packet of its that arrives
    /// while the machine is stopping starts it again: then it is never seen
    /// off, and what tells is the number of its starts.
    pub async fn restart(&self) {
        let boots = self.boots();
        let mut state = self.state.clone();
        self.switch.pressed.notify_one();
        let stopped = state.wait_for(|(on, count)| !on || *count > boots);
        within("the machine has stopped", stopped).await.unwrap();
        // Does nothing if it is on.
        self.button.send(self.mac).unwrap();
        let again = state.wait_for(|(on, count)| *on && *count > boots);
        within("the machine is on again", again).await.unwrap();
    }

    /// The machine stays on after it was told to go off, until
    /// [`release`](Self::release).
    pub fn hold(&self) {
        self.switch.held.store(true, Ordering::SeqCst);
    }

    pub fn release(&self) {
        self.switch.held.store(false, Ordering::SeqCst);
        self.switch.released.notify_one();
    }
}

/// The life of the machine.
struct Machine {
    options: NodeOptions,
    mac: MacAddr,
    wol: Arc<WolListener>,
    front: TlsFront,
    switch: Arc<Switch>,
    clock: Arc<JumpingClock>,
    engine: Arc<Mutex<Option<Arc<FakeLlamaSwap>>>>,
    settings: PathBuf,
    boot_id: PathBuf,
    state: watch::Sender<(bool, usize)>,
}

impl Machine {
    async fn live(self) {
        let mut seen = 0;
        loop {
            // Off. Packets that came while it was on did nothing.
            loop {
                let mine = self.wol.more_than(seen, self.mac).await;
                seen = self.wol.packets().len();
                if mine > 0 {
                    break;
                }
            }
            tokio::time::sleep(self.options.boot_time).await;
            let boot = self.state.borrow().1 + 1;
            std::fs::write(&self.boot_id, format!("boot-{boot}\n")).unwrap();
            let engine = Arc::new(FakeLlamaSwap::start(self.options.engine.clone()).await);
            engine.set_ready(self.options.engine_ready);
            self.front.lead_to(Some(&engine.url()));
            *self.engine.lock().unwrap() = Some(engine);
            let stop = CancellationToken::new();
            let clocks = Clocks {
                wall: Arc::new(SystemClock),
                monotonic: self.clock.clone(),
            };
            let agent = tokio::spawn(deceneo_agent::run(
                deceneo_agent::settings::Settings::load(&self.settings).unwrap(),
                self.switch.clone(),
                clocks,
                Watchdog::disabled(),
                stop.clone(),
            ));
            self.state.send_replace((true, boot));

            self.switch.pressed.notified().await;
            while self.switch.held.load(Ordering::SeqCst) {
                self.switch.released.notified().await;
            }
            seen = self.wol.packets().len();
            // systemd stops the agent, then everything is gone.
            stop.cancel();
            agent.await.unwrap().unwrap();
            self.front.lead_to(None);
            *self.engine.lock().unwrap() = None;
            self.state.send_replace((false, boot));
        }
    }
}

// The site.

/// The gateway of a site that is running.
struct Running {
    at: Addresses,
    shutdown: CancellationToken,
    task: JoinHandle<anyhow::Result<()>>,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

pub struct Site {
    pub nodes: Vec<Arc<Node>>,
    pub wol: Arc<WolListener>,
    pub ca: Authority,
    /// What the gateway serves. Changes are for [`put_config`](Self::put_config).
    pub config: Value,
    /// The key of the operator, made by `deceneo-ctl keygen`.
    pub operator_key: PathBuf,
    http: reqwest::Client,
    relay: Relay,
    gateway: Option<Running>,
    files: Files,
}

pub struct SiteOptions {
    pub nodes: Vec<(&'static str, NodeOptions)>,
    /// More lines for `[limits]` in the settings of the gateway.
    pub limits: String,
    /// How long after a wake packet the gateway sends another, if the node has
    /// not come. The usual value is longer than any test, so that packets can
    /// be counted: with a short one their number depends on how busy the
    /// machine is.
    pub wol_interval_s: u64,
}

impl Default for SiteOptions {
    fn default() -> Self {
        Self {
            nodes: vec![("node-a", NodeOptions::default())],
            limits: String::new(),
            wol_interval_s: 30,
        }
    }
}

impl Site {
    /// A gateway that is up and a node that is off.
    pub async fn new() -> Self {
        Self::with(SiteOptions::default()).await
    }

    pub async fn with(options: SiteOptions) -> Self {
        let files = Files::new();
        let ca = Authority::new("deceneo");
        files.write("ca.pem", &ca.pem());
        let gateway = ca.issue(&["127.0.0.1"], Usage::Server);
        files.write("gateway/cert.pem", &gateway.certificate);
        files.write("gateway/key.pem", &gateway.key);
        files.write("gateway/token", TOKEN);
        let wol = Arc::new(WolListener::start().await);
        let relay = Relay::start().await;
        let http = reqwest::Client::builder()
            .no_proxy()
            .tls_backend_preconfigured(trusting(&[&ca]))
            .build()
            .unwrap();
        let mut site = Self {
            nodes: Vec::new(),
            wol,
            ca,
            config: json!({
                "version": 1,
                "clients": [
                    {"id": "alice", "class": "interactive",
                     "key_sha256": sha256_hex(&client_key("alice"))},
                ],
                "models": [{"id": "qwen4-35b", "upstream": UPSTREAM}],
                "aliases": {"smart": {"model": "qwen4-35b"}},
                "nodes": [],
                "policy": {"wol_interval_s": options.wol_interval_s, "idle_timeout_s": IDLE.as_secs(),
                           "orphan_timeout_s": 2 * IDLE.as_secs()},
            }),
            operator_key: files.0.join("operator.key"),
            http,
            relay,
            gateway: None,
            files,
        };
        let public = site.keygen().await;
        for (index, (id, node)) in options.nodes.into_iter().enumerate() {
            let node = site.build(index, id, node, &public).await;
            site.nodes.push(Arc::new(node));
        }
        site.write_gateway_settings(&options.limits);
        site.start_gateway().await;
        site
    }

    async fn keygen(&self) -> String {
        let path = self.operator_key.to_str().unwrap();
        let made = self
            .ctl(&["--json", "keygen", "--id", "operator", "--out", path])
            .await;
        let made: Value = serde_json::from_str(&made.unwrap()).unwrap();
        made["public_key"].as_str().unwrap().to_owned()
    }

    /// Puts a machine together and adds it to the configuration.
    async fn build(&mut self, index: usize, id: &str, options: NodeOptions, key: &str) -> Node {
        let mac = format!("aa:bb:cc:dd:ee:{index:02x}");
        let identity = self.ca.issue(&["127.0.0.1"], Usage::Server);
        let front = TlsFront::leading_to(None, &identity).await;
        let url = front.url();
        let nodes = self.config["nodes"].as_array_mut().unwrap();
        nodes.push(json!({
            "id": id, "mac": mac, "address": format!("127.0.0.{}", index + 1),
            "llama_swap_url": url, "models": ["qwen4-35b"],
        }));
        self.show_certificate(id, &self.ca.issue(&[id], Usage::Client));
        self.files
            .write(&format!("{id}/llama-swap.key"), &node_key(id));
        let hostname = format!("{id}/proc/sys/kernel/hostname");
        self.files.write(&hostname, id);
        let text = format!(
            r#"
node_id = "{id}"
gateway_url = "wss://{relay}"
llama_swap_url = "{url}"
llama_swap_ca = "{dir}/ca.pem"
llama_swap_api_key_file = "{dir}/{id}/llama-swap.key"
lan_interface = "lan0"
state_dir = "{dir}/{id}/state"
sysfs_root = "{dir}/{id}/sys"
proc_root = "{dir}/{id}/proc"
boot_id_path = "{dir}/{id}/boot_id"
os_release_path = "{dir}/{id}/os-release"
command_keys = {{ operator = "{key}" }}

[tls]
ca = "{dir}/ca.pem"
cert = "{dir}/{id}/cert.pem"
key = "{dir}/{id}/key.pem"

[llama_swap_unit]
name = "llama-swap.service"

[timings]
settle_ms = 20
llama_swap_retry_ms = 10
backoff_min_ms = 10
backoff_max_ms = 40
tick_ms = 5
"#,
            relay = self.relay.address,
            dir = self.files.0.display(),
        );
        let settings = self.files.write(&format!("{id}/agent.toml"), &text);
        let switch = Arc::new(Switch::default());
        let clock = Arc::new(JumpingClock {
            real: MonotonicClock::new(),
            ahead_ms: AtomicI64::new(0),
        });
        let engine = Arc::new(Mutex::new(None));
        let mac: MacAddr = mac.parse().unwrap();
        let (state_tx, state) = watch::channel((false, 0));
        let machine = Machine {
            options: NodeOptions {
                engine: FakeOptions {
                    api_key: Some(node_key(id)),
                    ..options.engine
                },
                ..options
            },
            mac,
            wol: Arc::clone(&self.wol),
            front,
            switch: switch.clone(),
            clock: clock.clone(),
            engine: engine.clone(),
            settings,
            boot_id: self.files.0.join(id).join("boot_id"),
            state: state_tx,
        };
        Node {
            id: id.to_owned(),
            mac,
            button: UdpWakeSender::new(vec![self.wol.addr()]),
            switch,
            clock,
            engine,
            state,
            task: tokio::spawn(machine.live()),
        }
    }

    /// The certificate the agent of `node` has from its next connection on.
    pub fn show_certificate(&self, node: &str, identity: &deceneo_sim::Identity) {
        self.files
            .write(&format!("{node}/cert.pem"), &identity.certificate);
        self.files.write(&format!("{node}/key.pem"), &identity.key);
    }

    /// The key the agent of `node` shows to its llama-swap from its next start
    /// on: the right one, or one that is refused. The gateway has read the right
    /// one when it started.
    pub fn show_llama_swap_key(&self, node: &str, right: bool) {
        let key = if right {
            node_key(node)
        } else {
            "wrong".to_owned()
        };
        self.files.write(&format!("{node}/llama-swap.key"), &key);
    }

    fn write_gateway_settings(&self, limits: &str) {
        let keys: BTreeMap<&str, String> = self
            .nodes
            .iter()
            .map(|node| {
                let path = format!("{}/{}/llama-swap.key", self.files.0.display(), node.id);
                (node.id.as_str(), path)
            })
            .collect();
        let keys = toml::to_string(&keys).unwrap();
        let text = format!(
            r#"
config_file = "{dir}/gateway/config.toml"
database = "{dir}/gateway/gateway.db"

[clients]
listen = "127.0.0.1:0"
certificate = "{dir}/gateway/cert.pem"
key = "{dir}/gateway/key.pem"

[agents]
listen = "127.0.0.1:0"
certificate = "{dir}/gateway/cert.pem"
key = "{dir}/gateway/key.pem"
ca = "{dir}/ca.pem"

[control]
listen = "127.0.0.1:0"
token_file = "{dir}/gateway/token"

[nodes]
ca = "{dir}/ca.pem"

[nodes.api_key_files]
{keys}
[wake]
targets = ["{wol}"]

[limits]
{limits}

[timings]
commit_stream_after_ms = 20
tick_ms = 5
failure_pause_ms = 30
"#,
            dir = self.files.0.display(),
            wol = self.wol.addr(),
        );
        self.files.write("gateway/gateway.toml", &text);
        let config = toml::to_string(&self.config).unwrap();
        self.files.write("gateway/config.toml", &config);
    }

    /// Starts the gateway as its program does.
    pub async fn start_gateway(&mut self) {
        let path = self.files.0.join("gateway/gateway.toml");
        let settings = deceneo_gateway::settings::Settings::load(&path).unwrap();
        let wake = Arc::new(UdpWakeSender::new(settings.wake.targets.clone()));
        let gateway = Gateway::start(settings, Arc::new(SystemClock), wake)
            .await
            .unwrap();
        let shutdown = CancellationToken::new();
        self.relay
            .target
            .send_replace(Some(gateway.addresses().agents));
        self.gateway = Some(Running {
            at: gateway.addresses(),
            task: tokio::spawn(gateway.run(shutdown.clone())),
            shutdown,
        });
    }

    /// Stops it as SIGTERM does, and waits until it has.
    pub async fn stop_gateway(&mut self) {
        let mut gateway = self.gateway.take().unwrap();
        self.relay.target.send_replace(None);
        gateway.shutdown.cancel();
        within("the gateway has stopped", &mut gateway.task)
            .await
            .unwrap()
            .unwrap();
    }

    fn at(&self) -> Addresses {
        self.gateway.as_ref().unwrap().at
    }

    pub fn clients_address(&self) -> SocketAddr {
        self.at().clients
    }

    pub fn control_address(&self) -> SocketAddr {
        self.at().control
    }

    pub fn node(&self) -> &Arc<Node> {
        &self.nodes[0]
    }

    pub fn dir(&self) -> &Path {
        &self.files.0
    }

    /// How many times the agents have connected, or tried to.
    pub fn attempts(&self) -> usize {
        self.relay.accepted.load(Ordering::SeqCst)
    }

    // What the clients do.

    pub fn call(&self, client: &str, body: &Value) -> reqwest::RequestBuilder {
        self.http
            .post(format!("https://{}{CHAT}", self.at().clients))
            .bearer_auth(client_key(client))
            .body(body.to_string())
    }

    /// A streaming call to `smart`, read to its end.
    pub async fn chat(&self) -> Answer {
        Answer::of(self.call("alice", &streaming())).await
    }

    /// The same in the background.
    pub fn spawn_chat(&self) -> JoinHandle<Answer> {
        tokio::spawn(Answer::of(self.call("alice", &streaming())))
    }

    // What the operator does.

    /// A request to the control API; `body` null for none.
    pub async fn control(&self, method: &str, path: &str, body: &Value) -> Answer {
        let url = format!("http://{}{path}", self.at().control);
        let method = method.parse().unwrap();
        let mut request = self.http.request(method, url).bearer_auth(TOKEN);
        if !body.is_null() {
            request = request.body(body.to_string());
        }
        Answer::of(request).await
    }

    /// The same without the token, or with another one.
    pub async fn control_as(&self, token: Option<&str>, method: &str, path: &str) -> Answer {
        let url = format!("http://{}{path}", self.at().control);
        let mut request = self.http.request(method.parse().unwrap(), url);
        if let Some(token) = token {
            request = request.bearer_auth(token);
        }
        Answer::of(request).await
    }

    /// One of the lists, newest first.
    pub async fn list(&self, name: &str) -> Vec<Value> {
        let path = format!("/control/v1/{name}");
        let answer = self.control("GET", &path, &Value::Null).await;
        assert_eq!(answer.status, 200, "{}", answer.body);
        answer.json()[name].as_array().unwrap().clone()
    }

    pub async fn node_view(&self, node: &str) -> Option<Value> {
        let nodes = self.list("nodes").await;
        nodes.into_iter().find(|view| view["id"] == node)
    }

    pub async fn until_phase(&self, node: &str, phase: &str) {
        eventually(&format!("{node} is {phase}"), || async {
            self.node_view(node).await.unwrap()["phase"] == phase
        })
        .await;
    }

    pub async fn until_ready(&self, node: &str) {
        eventually(&format!("{node} is ready"), || async {
            self.node_view(node).await.unwrap()["ready"] == true
        })
        .await;
    }

    /// The gateway knows that a model is loaded on the node.
    pub async fn until_loaded(&self, node: &str) {
        eventually(&format!("a model is loaded on {node}"), || async {
            self.node_view(node).await.unwrap()["loaded"].is_string()
        })
        .await;
    }

    /// The calls once all of them are over, newest first.
    pub async fn finished_calls(&self) -> Vec<Value> {
        eventually("every call is over", || async {
            let calls = self.list("calls").await;
            calls.iter().all(|call| call["outcome"] != "pending")
        })
        .await;
        self.list("calls").await
    }

    /// Wakes a node with `deceneo-ctl` and waits until it can serve.
    pub async fn wake(&self, node: &str) {
        self.ctl(&["wake", "--node", node]).await.unwrap();
        self.until_ready(node).await;
    }

    /// The agent of a node has heard everything the gateway has sent it: it
    /// carries out an order that comes after.
    pub async fn until_heard(&self, node: &str) {
        let key = self.operator_key.to_str().unwrap();
        let order = ["command", "diagnostics", "--node", node, "--key", key];
        self.ctl(&order).await.unwrap();
    }

    pub async fn put_config(&self, config: &Value) -> Answer {
        self.control("PUT", "/control/v1/config", config).await
    }

    /// `deceneo-ctl`, as the operator runs it: what it prints.
    pub async fn ctl(&self, arguments: &[&str]) -> Result<String, Failure> {
        let at = self.gateway.as_ref().map(|gateway| gateway.at.control);
        let url = at.map(|at| format!("http://{at}")).unwrap_or_default();
        let token = self.files.0.join("gateway/token");
        let mut all = vec!["deceneo-ctl"];
        all.extend(arguments);
        all.extend(["--token-file", token.to_str().unwrap()]);
        if at.is_some() {
            all.extend(["--gateway", &url]);
        }
        let arguments = Arguments::try_parse_from(all).unwrap();
        let mut out = Vec::new();
        deceneo_ctl::run(arguments, &mut out).await?;
        Ok(String::from_utf8(out).unwrap())
    }
}

pub fn streaming() -> Value {
    json!({
        "model": "smart", "stream": true,
        "messages": [{"role": "user", "content": "hello"}],
    })
}

/// An answer read to its end.
#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    pub body: String,
}

impl Answer {
    pub async fn of(request: reqwest::RequestBuilder) -> Self {
        within("an answer", async {
            let response = request.send().await.unwrap();
            Self {
                status: response.status().as_u16(),
                body: response.text().await.unwrap(),
            }
        })
        .await
    }

    pub fn json(&self) -> Value {
        serde_json::from_str(&self.body).unwrap()
    }

    /// The states in the comments of the gateway, in order, each one once.
    pub fn states(&self) -> Vec<String> {
        let comments = self.body.lines();
        let mut states: Vec<String> = comments
            .filter_map(|line| line.strip_prefix(": deceneo "))
            .map(|data| {
                let data: Value = serde_json::from_str(data).unwrap();
                data["state"].as_str().unwrap().to_owned()
            })
            .collect();
        states.dedup();
        states
    }

    /// The whole answer of the engine arrived.
    pub fn is_whole(&self) -> bool {
        let text = |token: usize| self.body.contains(&format!("tok{token}"));
        self.status == 200 && (0..3).all(text) && self.body.contains("data: [DONE]")
    }
}
