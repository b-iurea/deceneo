//! A control API that answers what the test wants, the dashboard in front of
//! it, and a client that sends its requests byte by byte.

// Each test binary uses its own part of this.
#![allow(dead_code)]

use std::net::{Ipv4Addr, SocketAddr};
use std::os::unix::fs::PermissionsExt;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use axum::Router;
use axum::extract::Request;
use axum::http::StatusCode;
use axum::response::IntoResponse;
use deceneo_dashboard::cli::{Arguments, Network};
use deceneo_dashboard::{Conditions, Dashboard, Limits, password};
use deceneo_sim::{Authority, Usage, trusting};
use serde_json::{Value, json};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpSocket, TcpStream};
use tokio::task::JoinHandle;
use tokio::time::timeout;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;
use tokio_util::sync::CancellationToken;

pub const TOKEN: &str = "sentinel-token-of-the-control-api";
pub const WAIT: Duration = Duration::from_secs(10);
/// Nobody listens there.
pub const NOWHERE: &str = "127.0.0.1:1";

/// Everything the dashboard may ever ask, sorted.
pub const QUESTIONS: [&str; 6] = [
    "/control/v1/calls?limit=50",
    "/control/v1/commands?limit=10",
    "/control/v1/nodes",
    "/control/v1/sessions?limit=10",
    "/control/v1/telemetry",
    "/healthz",
];

pub async fn within<T>(future: impl Future<Output = T>) -> T {
    timeout(WAIT, future).await.expect("it never ends")
}

/// A file with a token in it, which goes when the test ends.
pub struct TokenFile(pub PathBuf);

impl TokenFile {
    pub fn new() -> Self {
        Self::holding(&format!("{TOKEN}\n"), 0o640)
    }

    pub fn holding(text: &str, mode: u32) -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("deceneo-dashboard-test-{}-{number}", std::process::id());
        let path = std::env::temp_dir().join(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        Self(path)
    }
}

impl Drop for TokenFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}

// The gateway.

pub enum Reply {
    Json(u16, Value),
    Text(&'static str),
    /// It takes the question and never answers.
    Nothing,
}

/// What a gateway where all is well says, one entry in each list.
pub fn all_well(path: &str) -> Reply {
    let body = match path {
        "/control/v1/nodes" => json!({
            "nodes": [{"id": "node-a", "phase": "online"}],
            "waiting": [{"call": 2, "waited_ms": 1500}], "waiting_calls": 1,
            "running": [{"call": 1, "node": "node-a"}], "running_calls": 1,
        }),
        "/control/v1/calls" => json!({"calls": [{"id": "c1"}]}),
        "/control/v1/sessions" => json!({"sessions": [{"id": 1}]}),
        "/control/v1/commands" => json!({"commands": [{"command_id": "k1"}]}),
        "/control/v1/telemetry" => json!({"telemetry": [{"node": "node-a", "at": 5}]}),
        "/healthz" => json!({"status": "ok"}),
        _ => return refusal(404, "unknown_path"),
    };
    Reply::Json(200, body)
}

pub fn refusal(status: u16, code: &str) -> Reply {
    Reply::Json(
        status,
        json!({"error": {"code": code, "message": "In words."}}),
    )
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Asked {
    pub method: String,
    pub target: String,
    pub headers: Vec<(String, String)>,
}

pub struct FakeGateway {
    pub address: SocketAddr,
    asked: Arc<Mutex<Vec<Asked>>>,
    task: JoinHandle<()>,
}

impl Drop for FakeGateway {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl FakeGateway {
    pub async fn start(answer: impl Fn(&str) -> Reply + Send + Sync + 'static) -> Self {
        let asked = Arc::new(Mutex::new(Vec::new()));
        let (noted, answer) = (Arc::clone(&asked), Arc::new(answer));
        let router = Router::new().fallback(move |request: Request| {
            let headers = request.headers().iter();
            noted.lock().unwrap().push(Asked {
                method: request.method().to_string(),
                target: request.uri().to_string(),
                headers: headers
                    .map(|(name, value)| (name.to_string(), value.to_str().unwrap().to_owned()))
                    .collect(),
            });
            let reply = answer(request.uri().path());
            async move {
                match reply {
                    Reply::Json(status, body) => {
                        let status = StatusCode::from_u16(status).unwrap();
                        (status, body.to_string()).into_response()
                    }
                    Reply::Text(text) => text.into_response(),
                    Reply::Nothing => std::future::pending().await,
                }
            }
        });
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });
        Self {
            address,
            asked,
            task,
        }
    }

    pub fn asked(&self) -> Vec<Asked> {
        self.asked.lock().unwrap().clone()
    }

    /// The paths asked for, sorted.
    pub fn targets(&self) -> Vec<String> {
        let mut targets: Vec<String> = self.asked().into_iter().map(|asked| asked.target).collect();
        targets.sort();
        targets
    }
}

// The dashboard.

pub struct Running {
    pub address: SocketAddr,
    pub shutdown: CancellationToken,
    pub task: JoinHandle<anyhow::Result<()>>,
    _token: TokenFile,
}

impl Drop for Running {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl Running {
    pub async fn before(gateway: &str) -> Self {
        let token = TokenFile::new();
        let arguments = Arguments {
            listen: "127.0.0.1:0".parse().unwrap(),
            gateway: gateway.parse().unwrap(),
            token_file: token.0.clone(),
            network: None,
        };
        let dashboard = Dashboard::start(&arguments).await.unwrap();
        let address = dashboard.address().unwrap();
        let shutdown = CancellationToken::new();
        Self {
            address,
            task: tokio::spawn(dashboard.run(shutdown.clone())),
            shutdown,
            _token: token,
        }
    }

    pub async fn ask(&self, method: &str, path: &str, host: &str) -> Answer {
        let head = format!("{method} {path} HTTP/1.1\r\nHost: {host}\r\n");
        self.send(&head).await
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.ask("GET", path, "localhost:7090").await
    }

    pub async fn overview(&self) -> Value {
        let answer = self.get("/api/overview").await;
        assert_eq!(answer.status, 200, "{answer:?}");
        assert_eq!(answer.header("content-type"), Some("application/json"));
        serde_json::from_str(&answer.body).unwrap()
    }

    /// `head` is the first line and the headers, each with its end.
    pub async fn send(&self, head: &str) -> Answer {
        ask(self.address, head).await
    }
}

#[derive(Debug, Clone)]
pub struct Answer {
    pub status: u16,
    /// The status line and the headers, in lower case.
    pub head: String,
    /// `Set-Cookie` as it came.
    pub cookie: String,
    pub body: String,
}

impl Answer {
    pub fn header(&self, name: &str) -> Option<&str> {
        let prefix = format!("{name}: ");
        self.head
            .lines()
            .find_map(|line| line.strip_prefix(&prefix))
    }
}

pub async fn ask(address: SocketAddr, head: &str) -> Answer {
    let stream = within(TcpStream::connect(address)).await.unwrap();
    talk(stream, head, "").await
}

/// Sends one request and reads until the other side closes.
pub async fn talk(
    mut stream: impl AsyncRead + AsyncWrite + Unpin,
    head: &str,
    body: &str,
) -> Answer {
    within(async {
        let request = format!("{head}Connection: close\r\n\r\n{body}");
        stream.write_all(request.as_bytes()).await.unwrap();
        let mut answer = String::new();
        stream.read_to_string(&mut answer).await.unwrap();
        let (head, body) = answer.split_once("\r\n\r\n").expect(&answer);
        let cookies: Vec<&str> = head
            .lines()
            .filter_map(|line| line.strip_prefix("set-cookie: "))
            .collect();
        let cookie = cookies.join(" AND ");
        let head = head.to_lowercase();
        let status = head.split(' ').nth(1).unwrap().parse().unwrap();
        Answer {
            status,
            head,
            cookie,
            body: body.to_owned(),
        }
    })
    .await
}

// The network way.

pub const PASSWORD: &str = "sentinel password & c\u{f2}";
/// What a browser writes in `Host`: a name, and a port that is not the real one,
/// as behind a port forwarding.
pub const HOST: &str = "dashboard.example:8443";
pub const NAMES: [&str; 2] = ["dashboard.example", "192.0.2.10"];
/// The devices of the house: all of 127.0.0.0/8 is this machine.
pub const OWNER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 1);
pub const OTHER: Ipv4Addr = Ipv4Addr::new(127, 0, 0, 2);

pub fn password_hash() -> &'static str {
    static HASH: OnceLock<String> = OnceLock::new();
    HASH.get_or_init(|| password::hash(PASSWORD).unwrap())
}

/// The files of the network way, and a client that trusts the certificate.
pub struct Files {
    pub certificate: TokenFile,
    pub key: TokenFile,
    pub password: TokenFile,
    pub token: TokenFile,
    pub trust: ClientConfig,
}

impl Files {
    pub fn new() -> Self {
        let authority = Authority::new("test");
        let identity = authority.issue(&NAMES, Usage::Server);
        Self {
            certificate: TokenFile::holding(&identity.certificate, 0o644),
            key: TokenFile::holding(&identity.key, 0o640),
            password: TokenFile::holding(password_hash(), 0o600),
            token: TokenFile::new(),
            trust: trusting(&[&authority]),
        }
    }

    pub fn network(&self) -> Network {
        Network {
            certificate: self.certificate.0.clone(),
            key: self.key.0.clone(),
            password_file: self.password.0.clone(),
            names: NAMES.map(str::to_owned).to_vec(),
        }
    }

    /// The same, for the command line.
    pub fn options(&self) -> Vec<String> {
        let network = self.network();
        let mut options = Vec::new();
        for (option, file) in [
            ("--token-file", &self.token.0),
            ("--certificate", &network.certificate),
            ("--key", &network.key),
            ("--password-file", &network.password_file),
        ] {
            options.extend([option.to_owned(), file.to_str().unwrap().to_owned()]);
        }
        for name in network.names {
            options.extend(["--name".to_owned(), name]);
        }
        options
    }
}

/// The time the dashboard goes by, moved by hand.
#[derive(Clone, Default)]
pub struct Hand(Arc<AtomicU64>);

impl Hand {
    pub fn advance(&self, by: Duration) {
        let by = u64::try_from(by.as_millis()).unwrap();
        self.0.fetch_add(by, Ordering::SeqCst);
    }

    fn conditions(&self, limits: Limits) -> Conditions {
        let (start, moved) = (Instant::now(), Arc::clone(&self.0));
        Conditions {
            now: Arc::new(move || start + Duration::from_millis(moved.load(Ordering::SeqCst))),
            limits,
        }
    }
}

/// A dashboard that is on the network.
pub struct House {
    pub address: SocketAddr,
    pub clock: Hand,
    pub shutdown: CancellationToken,
    pub task: JoinHandle<anyhow::Result<()>>,
    pub files: Files,
}

impl Drop for House {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl House {
    pub async fn before(gateway: &str) -> Self {
        Self::with(gateway, Files::new(), Limits::default()).await
    }

    pub async fn with(gateway: &str, files: Files, limits: Limits) -> Self {
        let arguments = Arguments {
            listen: "127.0.0.1:0".parse().unwrap(),
            gateway: gateway.parse().unwrap(),
            token_file: files.token.0.clone(),
            network: Some(files.network()),
        };
        let clock = Hand::default();
        let conditions = clock.conditions(limits);
        let dashboard = Dashboard::start_in(&arguments, conditions).await.unwrap();
        let address = dashboard.address().unwrap();
        let shutdown = CancellationToken::new();
        Self {
            address,
            clock,
            task: tokio::spawn(dashboard.run(shutdown.clone())),
            shutdown,
            files,
        }
    }

    pub fn visitor(&self, from: Ipv4Addr) -> Visitor {
        Visitor {
            address: self.address,
            from,
            trust: self.files.trust.clone(),
            cookie: None,
        }
    }
}

/// A browser of the network way.
#[derive(Clone)]
pub struct Visitor {
    pub address: SocketAddr,
    pub from: Ipv4Addr,
    pub trust: ClientConfig,
    /// As it goes back: `name=value`.
    pub cookie: Option<String>,
}

impl Visitor {
    pub async fn connect(&self) -> TcpStream {
        let socket = TcpSocket::new_v4().unwrap();
        socket.bind(SocketAddr::from((self.from, 0))).unwrap();
        within(socket.connect(self.address)).await.unwrap()
    }

    pub async fn secure(&self) -> TlsStream<TcpStream> {
        let connector = TlsConnector::from(Arc::new(self.trust.clone()));
        let name = ServerName::try_from(NAMES[0]).unwrap();
        within(connector.connect(name, self.connect().await))
            .await
            .unwrap()
    }

    /// `head` is the first line and the headers, each with its end. The cookie is
    /// added.
    pub async fn send(&self, head: &str, body: &str) -> Answer {
        let cookie = self.cookie.iter();
        let cookie: String = cookie.map(|it| format!("Cookie: {it}\r\n")).collect();
        talk(self.secure().await, &format!("{head}{cookie}"), body).await
    }

    pub async fn ask(&self, method: &str, path: &str) -> Answer {
        let head = format!("{method} {path} HTTP/1.1\r\nHost: {HOST}\r\n");
        self.send(&head, "").await
    }

    pub async fn get(&self, path: &str) -> Answer {
        self.ask("GET", path).await
    }

    /// As the form of the page does.
    pub async fn post(&self, path: &str, body: &str) -> Answer {
        self.send(&post(path, &format!("https://{HOST}"), body), body)
            .await
    }

    pub async fn type_in(&self, password: &str) -> Answer {
        self.post("/sign-in", &form(password)).await
    }

    /// Signs in, and keeps the cookie.
    pub async fn sign_in(&mut self) {
        let answer = self.type_in(PASSWORD).await;
        assert_eq!(answer.status, 303, "{answer:?}");
        self.cookie = Some(answer.session());
    }

    pub async fn is_in(&self) -> bool {
        let answer = self.get("/api/overview").await;
        assert!([200, 401].contains(&answer.status), "{answer:?}");
        answer.status == 200
    }
}

/// The head of a `POST`.
pub fn post(path: &str, origin: &str, body: &str) -> String {
    format!(
        "POST {path} HTTP/1.1\r\nHost: {HOST}\r\nOrigin: {origin}\r\n\
         Content-Type: application/x-www-form-urlencoded\r\nContent-Length: {}\r\n",
        body.len()
    )
}

/// What a browser sends for the only field of the form.
pub fn form(password: &str) -> String {
    let bytes = password.bytes().map(|byte| match byte {
        b' ' => "+".to_owned(),
        b'a'..=b'z' => char::from(byte).to_string(),
        _ => format!("%{byte:02X}"),
    });
    format!("password={}", bytes.collect::<String>())
}

impl Answer {
    /// The cookie of the session, as it goes back.
    pub fn session(&self) -> String {
        // `head` is in lower case, and the value of the cookie is not.
        self.cookie.split(';').next().unwrap().to_owned()
    }
}
