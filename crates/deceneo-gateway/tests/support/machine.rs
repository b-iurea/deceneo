//! The machine a gateway runs on: certificates, secrets and settings in files,
//! and clients that speak TLS to its ports.

use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};

use deceneo_gateway::settings::Settings;
use deceneo_proto::PROTOCOL_VERSION;
use deceneo_sim::{Authority, Identity, Usage, trusting};
use futures_util::SinkExt;
use serde_json::{Value, json};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::client::TlsStream;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto};
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::Message as Frame;

use super::within;

/// Files that go when the test ends.
pub struct Files(PathBuf);

impl Files {
    pub fn new() -> Self {
        static NEXT: AtomicUsize = AtomicUsize::new(0);
        let number = NEXT.fetch_add(1, Ordering::Relaxed);
        let name = format!("deceneo-gateway-files-{}-{number}", std::process::id());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }

    pub fn path(&self, name: &str) -> PathBuf {
        self.0.join(name)
    }

    pub fn write(&self, name: &str, text: &str, mode: u32) -> PathBuf {
        use std::os::unix::fs::PermissionsExt;
        let path = self.path(name);
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
        path
    }

    pub fn identity(&self, identity: &Identity) -> (PathBuf, PathBuf) {
        (
            self.write("cert.pem", &identity.certificate, 0o644),
            self.write("key.pem", &identity.key, 0o600),
        )
    }
}

impl Drop for Files {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A TLS client that trusts `ca` and shows `identity`, if there is one.
pub fn showing(ca: &Authority, identity: Option<&Identity>) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    let authority = CertificateDer::from_pem_slice(ca.pem().as_bytes()).unwrap();
    roots.add(authority).unwrap();
    #[expect(deprecated, reason = "the provider of the project")]
    let provider = Arc::new(crypto::ring::default_provider());
    let builder = ClientConfig::builder_with_provider(provider)
        .with_protocol_versions(&[&TLS13])
        .unwrap()
        .with_root_certificates(roots);
    let Some(identity) = identity else {
        return builder.with_no_client_auth();
    };
    let chain = CertificateDer::from_pem_slice(identity.certificate.as_bytes()).unwrap();
    let key = PrivateKeyDer::from_pem_slice(identity.key.as_bytes()).unwrap();
    builder.with_client_auth_cert(vec![chain], key).unwrap()
}

pub async fn encrypted(
    addr: SocketAddr,
    config: ClientConfig,
) -> std::io::Result<TlsStream<TcpStream>> {
    let tcp = TcpStream::connect(addr).await.unwrap();
    let name = ServerName::try_from("127.0.0.1").unwrap();
    within(TlsConnector::from(Arc::new(config)).connect(name, tcp)).await
}

/// The connection of an agent.
pub type Link = WebSocketStream<TlsStream<TcpStream>>;

pub async fn link(addr: SocketAddr, config: ClientConfig) -> Result<Link, String> {
    let stream = encrypted(addr, config).await.map_err(|e| e.to_string())?;
    let upgrade = tokio_tungstenite::client_async("ws://gateway/agent/v1", stream);
    let (link, _) = within(upgrade).await.map_err(|e| e.to_string())?;
    Ok(link)
}

pub async fn say_hello(link: &mut Link, node: &str) {
    let hello = json!({
        "type": "hello", "protocol_version": PROTOCOL_VERSION, "node_id": node,
        "boot_id": "boot-1", "agent_version": "0.1.0", "hostname": node,
    });
    tell(link, &hello).await;
}

pub async fn tell(link: &mut Link, message: &Value) {
    let frame = Frame::text(message.to_string());
    link.send(frame).await.unwrap();
}

pub const TOKEN: &str = "0123456789abcdef0123456789abcdef";
/// What llama-swap on `node-a` asks for.
pub const NODE_KEY: &str = "the-key-of-node-a";

/// Everything a gateway needs, in a directory: its ports are 0, its certificate
/// is for 127.0.0.1, one authority vouches for everybody.
pub struct Machine {
    pub ca: Authority,
    files: Files,
}

impl Machine {
    pub fn new(config: &Value) -> Self {
        let ca = Authority::new("deceneo");
        let files = Files::new();
        files.identity(&ca.issue(&["127.0.0.1"], Usage::Server));
        files.write("ca.pem", &ca.pem(), 0o644);
        files.write("token", TOKEN, 0o600);
        files.write("node-a.key", NODE_KEY, 0o600);
        let machine = Self { ca, files };
        machine.configure(config);
        machine.write_settings("");
        machine
    }

    /// Writes the configuration file.
    pub fn configure(&self, config: &Value) {
        let text = toml::to_string(config).unwrap();
        self.files.write("config.toml", &text, 0o644);
    }

    /// Writes the settings, with `more` at the end.
    pub fn write_settings(&self, more: &str) -> PathBuf {
        let text = format!(
            r#"
config_file = "DIR/config.toml"
database = "DIR/gateway.db"

[clients]
listen = "127.0.0.1:0"
certificate = "DIR/cert.pem"
key = "DIR/key.pem"

[agents]
listen = "127.0.0.1:0"
certificate = "DIR/cert.pem"
key = "DIR/key.pem"
ca = "DIR/ca.pem"

[control]
listen = "127.0.0.1:0"
token_file = "DIR/token"

[nodes]
ca = "DIR/ca.pem"
api_key_files = {{ node-a = "DIR/node-a.key" }}

[timings]
tick_ms = 5
failure_pause_ms = 30
{more}"#
        );
        let dir = self.files.0.display().to_string();
        let text = text.replace("DIR", &dir);
        self.files.write("gateway.toml", &text, 0o644)
    }

    pub fn dir(&self) -> &Path {
        &self.files.0
    }

    pub fn file(&self, name: &str) -> PathBuf {
        self.files.path(name)
    }

    pub fn write(&self, name: &str, text: &str, mode: u32) -> PathBuf {
        self.files.write(name, text, mode)
    }

    /// As the program reads them.
    pub fn settings(&self) -> Settings {
        Settings::load(&self.file("gateway.toml")).unwrap()
    }

    /// A client of the API, or a dashboard: it trusts the authority.
    pub fn http(&self) -> reqwest::Client {
        reqwest::Client::builder()
            .no_proxy()
            .tls_backend_preconfigured(trusting(&[&self.ca]))
            .build()
            .unwrap()
    }
}
