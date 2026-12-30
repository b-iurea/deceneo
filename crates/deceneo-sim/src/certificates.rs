//! Certificates for the tests, and TLS in front of a server that has none.

use std::net::Ipv4Addr;
use std::sync::Arc;

use rcgen::{
    BasicConstraints, CertificateParams, CertifiedIssuer, DnType, ExtendedKeyUsagePurpose, IsCa,
    KeyPair,
};
use tokio::io::copy_bidirectional;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::JoinSet;
use tokio_rustls::TlsAcceptor;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::{ClientConfig, RootCertStore, ServerConfig, crypto};

use crate::{AbortOnDrop, bound};

/// What a certificate says it is for (its extended key usage).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Usage {
    /// Nothing is said: it is good for everything.
    Any,
    Server,
    Client,
}

/// A certificate and its private key, in PEM.
#[derive(Clone)]
pub struct Identity {
    pub certificate: String,
    pub key: String,
}

/// An authority that signs what a test asks for.
pub struct Authority(CertifiedIssuer<'static, KeyPair>);

/// What `rcgen` says no to is a mistake in the test.
#[expect(
    clippy::expect_used,
    reason = "test support crate: a certificate that cannot be made must stop the test with a clear message"
)]
fn made<T, E: std::fmt::Debug>(result: Result<T, E>) -> T {
    result.expect("deceneo-sim: cannot make a certificate")
}

impl Authority {
    pub fn new(name: &str) -> Self {
        let mut params = made(CertificateParams::new(Vec::new()));
        params.distinguished_name.push(DnType::CommonName, name);
        params.is_ca = IsCa::Ca(BasicConstraints::Unconstrained);
        let key = made(KeyPair::generate());
        Self(made(CertifiedIssuer::self_signed(params, key)))
    }

    /// The certificate of the authority itself.
    pub fn pem(&self) -> String {
        self.0.pem()
    }

    /// A certificate for `names`, each an IP address or a DNS name.
    pub fn issue(&self, names: &[&str], usage: Usage) -> Identity {
        let names: Vec<String> = names.iter().map(|name| (*name).to_owned()).collect();
        let mut params = made(CertificateParams::new(names));
        params.extended_key_usages = match usage {
            Usage::Any => Vec::new(),
            Usage::Server => vec![ExtendedKeyUsagePurpose::ServerAuth],
            Usage::Client => vec![ExtendedKeyUsagePurpose::ClientAuth],
        };
        let key = made(KeyPair::generate());
        Identity {
            certificate: made(params.signed_by(&key, &self.0)).pem(),
            key: key.serialize_pem(),
        }
    }
}

/// The TLS side of a client that trusts these authorities and no other. With
/// none it is good for plain HTTP only: `reqwest` wants to know which
/// cryptography to use even for that.
pub fn trusting(authorities: &[&Authority]) -> ClientConfig {
    let mut roots = RootCertStore::empty();
    for authority in authorities {
        made(roots.add(authority.0.der().clone()));
    }
    made(ClientConfig::builder_with_provider(provider()).with_safe_default_protocol_versions())
        .with_root_certificates(roots)
        .with_no_client_auth()
}

fn provider() -> Arc<crypto::CryptoProvider> {
    #[expect(deprecated, reason = "the provider of the project")]
    let provider = crypto::ring::default_provider();
    Arc::new(provider)
}

/// TLS in front of a plain server on this machine: what arrives encrypted goes
/// on in clear, and back. Its port stays the same when the server behind it
/// changes. Closes everything when dropped.
pub struct TlsFront {
    port: u16,
    server: watch::Sender<Option<String>>,
    _task: AbortOnDrop,
}

impl TlsFront {
    /// `server` is like `http://127.0.0.1:41233`.
    ///
    /// # Panics
    ///
    /// If the certificate is not usable, or the loopback address cannot be
    /// bound.
    pub async fn start(server: &str, identity: &Identity) -> Self {
        Self::leading_to(Some(server), identity).await
    }

    /// Like [`start`](Self::start), with nobody behind it yet if `server` is
    /// `None`: every connection is closed at once.
    ///
    /// # Panics
    ///
    /// Like [`start`](Self::start).
    pub async fn leading_to(server: Option<&str>, identity: &Identity) -> Self {
        let listener = bound(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await);
        let port = bound(listener.local_addr()).port();
        let acceptor = acceptor(identity);
        let (server, target) = watch::channel(server.map(address));
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let (acceptor, mut target) = (acceptor.clone(), target.clone());
                connections.spawn(async move {
                    let Some(server) = target.borrow_and_update().clone() else {
                        return;
                    };
                    tokio::select! {
                        _ = target.changed() => {}
                        () = pass(acceptor, stream, server) => {}
                    }
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Self {
            port,
            server,
            _task: AbortOnDrop(task),
        }
    }

    /// From now on it leads there, or nowhere. The open connections are
    /// cut, as when a machine goes off.
    pub fn lead_to(&self, server: Option<&str>) {
        self.server.send_replace(server.map(address));
    }

    /// Like `https://127.0.0.1:41234`.
    pub fn url(&self) -> String {
        format!("https://127.0.0.1:{}", self.port)
    }
}

fn address(server: &str) -> String {
    server.trim_start_matches("http://").to_owned()
}

async fn pass(acceptor: TlsAcceptor, stream: TcpStream, server: String) {
    // Who does not trust the certificate hangs up here.
    let Ok(mut stream) = acceptor.accept(stream).await else {
        return;
    };
    if let Ok(mut server) = TcpStream::connect(server).await {
        let _ = copy_bidirectional(&mut stream, &mut server).await;
    }
}

fn acceptor(identity: &Identity) -> TlsAcceptor {
    let chain = vec![made(CertificateDer::from_pem_slice(
        identity.certificate.as_bytes(),
    ))];
    let key = made(PrivateKeyDer::from_pem_slice(identity.key.as_bytes()));
    let config = made(
        ServerConfig::builder_with_provider(provider())
            .with_safe_default_protocol_versions()
            .and_then(|builder| builder.with_no_client_auth().with_single_cert(chain, key)),
    );
    TlsAcceptor::from(Arc::new(config))
}
