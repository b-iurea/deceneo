#![allow(clippy::unwrap_used, clippy::expect_used)]

//! TLS on loopback, with certificates made here.

mod support;

use std::sync::Arc;
use std::time::Duration;

use deceneo_agent::llama_swap::{Update, follow};
use deceneo_agent::settings::{Settings, TlsFiles};
use deceneo_proto::AgentMessage;
use futures_util::StreamExt;
use rcgen::{BasicConstraints, CertificateParams, CertifiedIssuer, DnType, IsCa, KeyPair};
use support::*;
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::server::WebPkiClientVerifier;
use tokio_rustls::rustls::{RootCertStore, ServerConfig, crypto};
use tokio_tungstenite::accept_async;
use tokio_tungstenite::tungstenite::Message as Frame;

type Authority = CertifiedIssuer<'static, KeyPair>;

fn authority(name: &str) -> Authority {
    let mut params = CertificateParams::new(Vec::new()).unwrap();
    params.distinguished_name.push(DnType::CommonName, name);
    params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
    CertifiedIssuer::self_signed(params, KeyPair::generate().unwrap()).unwrap()
}

/// A certificate for `name` and its key, in PEM.
fn certificate(authority: &Authority, name: &str) -> (String, String) {
    let key = KeyPair::generate().unwrap();
    let params = CertificateParams::new(vec![name.to_owned()]).unwrap();
    let certificate = params.signed_by(&key, authority).unwrap();
    (certificate.pem(), key.serialize_pem())
}

/// A server whose certificate is signed by `authority`; it wants a client
/// certificate signed by `clients`, if there is one.
fn acceptor(authority: &Authority, clients: Option<&Authority>) -> TlsAcceptor {
    acceptor_for("127.0.0.1", authority, clients)
}

/// The same, with a certificate for `name`.
fn acceptor_for(name: &str, authority: &Authority, clients: Option<&Authority>) -> TlsAcceptor {
    #[expect(deprecated, reason = "the provider of the project")]
    let provider = Arc::new(crypto::ring::default_provider());
    let builder = ServerConfig::builder_with_provider(Arc::clone(&provider))
        .with_safe_default_protocol_versions()
        .unwrap();
    let builder = match clients {
        None => builder.with_no_client_auth(),
        Some(clients) => {
            let mut roots = RootCertStore::empty();
            roots.add(clients.der().clone()).unwrap();
            let verifier = WebPkiClientVerifier::builder_with_provider(Arc::new(roots), provider)
                .build()
                .unwrap();
            builder.with_client_cert_verifier(verifier)
        }
    };
    let (certificate, key) = certificate(authority, name);
    let chain = vec![CertificateDer::from_pem_slice(certificate.as_bytes()).unwrap()];
    let key = PrivateKeyDer::from_pem_slice(key.as_bytes()).unwrap();
    TlsAcceptor::from(Arc::new(builder.with_single_cert(chain, key).unwrap()))
}

/// Settings for a gateway that `trusted` vouches for, with a certificate of
/// the node signed by `signer`.
fn with_tls(
    node: &FakeNode,
    mut settings: Settings,
    port: u16,
    trusted: &Authority,
    signer: &Authority,
) -> Settings {
    let (certificate, key) = certificate(signer, "node-b");
    node.write("ca.pem", &trusted.pem());
    node.write("node.pem", &certificate);
    node.write("node.key", &key);
    settings.gateway_url = format!("wss://127.0.0.1:{port}");
    settings.tls = Some(TlsFiles {
        ca: node.dir().join("ca.pem"),
        cert: node.dir().join("node.pem"),
        key: node.dir().join("node.key"),
    });
    settings
}

#[tokio::test]
async fn both_ends_of_the_link_check_each_other() {
    let node = FakeNode::new();
    let sim = llama_swap(Duration::from_millis(1)).await;
    let (ours, other) = (authority("ours"), authority("other"));
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let settings = settings(&node, &sim.url());

    // A good pair.
    let good = with_tls(&node, settings.clone(), port, &ours, &ours);
    let agent = Agent::start(&good);
    let (stream, _) = within("a connection", listener.accept()).await.unwrap();
    let acceptor_ = acceptor(&ours, Some(&ours));
    let stream = within("the handshake", acceptor_.accept(stream))
        .await
        .unwrap();
    let mut socket = within("the upgrade", accept_async(stream)).await.unwrap();
    let Some(Ok(Frame::Text(text))) = within("hello", socket.next()).await else {
        panic!("no message");
    };
    let message: AgentMessage = serde_json::from_str(&text).unwrap();
    assert!(matches!(message, AgentMessage::Hello(_)), "{message:?}");
    agent.stop().await;

    // A gateway signed by somebody else: the agent hangs up before it says
    // anything, and says why.
    let agent = Agent::start(&good);
    let (stream, _) = within("a connection", listener.accept()).await.unwrap();
    let handshake = within("the refusal", acceptor(&other, None).accept(stream)).await;
    let error = handshake.expect_err("the agent trusted it").to_string();
    assert!(error.contains("UnknownCA"), "{error}");
    agent.stop().await;

    // Signed by the right authority, for another machine of the same network.
    let agent = Agent::start(&good);
    let (stream, _) = within("a connection", listener.accept()).await.unwrap();
    let handshake = within(
        "the refusal",
        acceptor_for("node-a", &ours, None).accept(stream),
    )
    .await;
    let error = handshake.expect_err("the agent trusted it").to_string();
    assert!(error.contains("BadCertificate"), "{error}");
    agent.stop().await;

    // And a node signed by somebody else is refused by the gateway.
    let bad = with_tls(&node, settings, port, &ours, &other);
    let agent = Agent::start(&bad);
    let (stream, _) = within("a connection", listener.accept()).await.unwrap();
    let handshake = within("the refusal", acceptor_.accept(stream)).await;
    assert!(handshake.is_err());
    agent.stop().await;
}

/// llama-swap behind TLS: every connection is passed on to the simulator.
async fn encrypted(authority: &Authority, sim: String) -> String {
    let acceptor = acceptor(authority, None);
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://{}", listener.local_addr().unwrap());
    let sim = sim.strip_prefix("http://").unwrap().to_owned();
    tokio::spawn(async move {
        loop {
            let (stream, _) = listener.accept().await.unwrap();
            let (acceptor, sim) = (acceptor.clone(), sim.clone());
            tokio::spawn(async move {
                if let Ok(mut stream) = acceptor.accept(stream).await {
                    let mut sim = TcpStream::connect(sim).await.unwrap();
                    let _ = copy_bidirectional(&mut stream, &mut sim).await;
                }
            });
        }
    });
    url
}

#[tokio::test]
async fn llama_swap_is_checked_against_its_own_authority() {
    let node = FakeNode::new();
    let sim = llama_swap(Duration::from_millis(1)).await;
    let (ours, other) = (authority("ours"), authority("other"));
    let mut settings = settings(&node, &sim.url());
    settings.llama_swap_url = encrypted(&ours, sim.url()).await;
    settings.llama_swap_ca = Some(node.dir().join("ca.pem"));

    node.write("ca.pem", &ours.pem());
    let mut llama_swap = follow(&settings).unwrap();
    within("llama-swap to be ready", async {
        while !matches!(llama_swap.updates.recv().await.unwrap(), Update::Answering(state) if state.ready)
        {}
    })
    .await;

    node.write("ca.pem", &other.pem());
    let mut llama_swap = follow(&settings).unwrap();
    let update = within("an update", llama_swap.updates.recv())
        .await
        .unwrap();
    let Update::Silent {
        answered: true,
        why,
    } = update
    else {
        panic!("{update:?}");
    };
    assert!(why.contains("UnknownIssuer"), "{why}");
}

#[test]
fn files_that_cannot_be_used_are_named_and_not_quoted() {
    let node = FakeNode::new();
    let ours = authority("ours");
    let settings = settings(&node, "http://127.0.0.1:1");
    let settings = with_tls(&node, settings, 1, &ours, &ours);
    node.write("node.key", "-----BEGIN SECRET-----\n");
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let error = runtime.block_on(async {
        let agent = deceneo_agent::run(
            settings,
            Arc::new(FakePower::default()),
            deceneo_agent::clock::Clocks::system(),
            deceneo_agent::watchdog::Watchdog::disabled(),
            tokio_util::sync::CancellationToken::new(),
        );
        within("the refusal", agent).await.unwrap_err()
    });
    let error = format!("{error:#}");
    assert!(error.contains("node.key"), "{error}");
    assert!(!error.contains("SECRET"), "{error}");
}
