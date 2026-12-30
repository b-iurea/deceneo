//! TLS of the gateway: rustls with `ring`, version 1.3 alone.
//!
//! - Towards the **clients** it shows its certificate, and knows them by their
//!   API key.
//! - Towards the **agents** it shows its certificate and wants theirs, signed
//!   by the internal authority. The node is the one the certificate names
//!   ([`node_of`]): nothing the agent says counts.
//! - Towards **llama-swap** it is the client, and accepts a certificate of the
//!   internal authority alone. The authorities the system trusts are never
//!   used: a certificate that any of them would issue is worth nothing here.
//!
//! Certificates and keys are read once, when the gateway starts. No error
//! repeats what a file says.

use std::net::{IpAddr, Ipv4Addr};
use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use deceneo_proto::NodeId;
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer, ServerName};
use tokio_rustls::rustls::server::{NoServerSessionStorage, WebPkiClientVerifier};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{ClientConfig, ConfigBuilder, RootCertStore, ServerConfig, crypto};

use crate::secret::read_secret;

/// The only protocol spoken on every port, said aloud so that a client that
/// prefers HTTP/2 does not begin with it.
const HTTP_1_1: &[u8] = b"http/1.1";

/// For the port of the clients. `certificate` is a PEM file: the certificate
/// of the gateway, followed by its chain if there is one.
pub fn for_clients(certificate: &Path, key: &Path) -> anyhow::Result<Arc<ServerConfig>> {
    let builder = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth();
    server(builder, certificate, key).map(Arc::new)
}

/// For the port of the agents: `authority` is the one that signs the
/// certificates of the nodes. One made only for servers is refused.
pub fn for_agents(
    certificate: &Path,
    key: &Path,
    authority: &Path,
) -> anyhow::Result<Arc<ServerConfig>> {
    let verifier =
        WebPkiClientVerifier::builder_with_provider(Arc::new(roots(authority)?), provider())
            .build()
            .with_context(|| format!("unusable authority in {}", authority.display()))?;
    let builder = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS13])?
        .with_client_cert_verifier(verifier);
    let mut config = server(builder, certificate, key)?;
    // An agent connects once and stays: every connection shows its certificate
    // and has it checked, none goes on from an earlier one.
    config.session_storage = Arc::new(NoServerSessionStorage {});
    config.send_tls13_tickets = 0;
    Ok(Arc::new(config))
}

/// Towards llama-swap on the nodes. Without an authority nothing is trusted:
/// good for nodes reached over plain HTTP on this machine.
pub fn to_nodes(authority: Option<&Path>) -> anyhow::Result<ClientConfig> {
    let roots = authority.map(roots).transpose()?;
    let mut config = ClientConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS13])?
        .with_root_certificates(roots.unwrap_or_else(RootCertStore::empty))
        .with_no_client_auth();
    config.alpn_protocols = vec![HTTP_1_1.to_vec()];
    Ok(config)
}

/// Why a certificate that the internal authority has signed names no node.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub(crate) enum NotANode {
    #[error("no usable certificate")]
    NoCertificate,
    #[error("the certificate must have exactly one DNS name, and it has {0}")]
    Names(usize),
    #[error("the DNS name in the certificate is not the id of a node")]
    Name,
    #[error("the names in the certificate cannot be used")]
    Unreadable,
}

/// The node a verified certificate chain belongs to: its first certificate must
/// have exactly one DNS name, and that name must be a node id.
pub(crate) fn node_of(chain: Option<&[CertificateDer<'_>]>) -> Result<NodeId, NotANode> {
    let certificate = chain
        .and_then(<[_]>::first)
        .ok_or(NotANode::NoCertificate)?;
    let certificate =
        webpki::EndEntityCert::try_from(certificate).map_err(|_| NotANode::NoCertificate)?;
    let count = dns_names(&certificate)?;
    let mut names = certificate.valid_dns_names();
    match (count, names.next()) {
        (1, Some(name)) => NodeId::new(name).map_err(|_| NotANode::Name),
        (1, None) => Err(NotANode::Name),
        _ => Err(NotANode::Names(count)),
    }
}

/// How many DNS names the certificate has, those that are not well formed
/// included: `valid_dns_names` skips them, and a certificate for `node-a` and
/// `*.lan` would pass for one of `node-a` alone.
///
/// `webpki` lists all the names in one place only, the error for a certificate
/// that is not valid for the name asked for. So it is asked for an address that
/// belongs to nobody. If the way it writes them changed, no DNS name would be
/// found and no agent let in.
fn dns_names(certificate: &webpki::EndEntityCert<'_>) -> Result<usize, NotANode> {
    let nobody = ServerName::from(IpAddr::from(Ipv4Addr::UNSPECIFIED));
    match certificate.verify_is_valid_for_subject_name(&nobody) {
        Err(webpki::Error::CertNotValidForName(context)) => {
            let names = context.presented.iter();
            Ok(names.filter(|name| name.starts_with("DnsName(")).count())
        }
        // It names that address, or its names cannot be read.
        Ok(()) | Err(_) => Err(NotANode::Unreadable),
    }
}

/// Named every time, and never installed as the default of the process: what is
/// made here works whatever ran before it.
fn provider() -> Arc<crypto::CryptoProvider> {
    #[expect(
        deprecated,
        reason = "deprecated for lack of post-quantum key exchange; the project uses `ring` because the alternative complicates the static build (docs/decisions/0003-agent.md)"
    )]
    let provider = crypto::ring::default_provider();
    Arc::new(provider)
}

fn server(
    builder: ConfigBuilder<ServerConfig, tokio_rustls::rustls::server::WantsServerCert>,
    certificate: &Path,
    key: &Path,
) -> anyhow::Result<ServerConfig> {
    let chain = certificates(certificate)?;
    let pem = read_secret(key)?;
    let private = PrivateKeyDer::from_pem_slice(pem.expose().as_bytes())
        .map_err(|_| anyhow::anyhow!("no usable private key in {}", key.display()))?;
    let mut config = builder.with_single_cert(chain, private).with_context(|| {
        format!(
            "the certificate in {} and the key in {} do not go together",
            certificate.display(),
            key.display()
        )
    })?;
    config.alpn_protocols = vec![HTTP_1_1.to_vec()];
    Ok(config)
}

fn roots(path: &Path) -> anyhow::Result<RootCertStore> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates(path)? {
        roots
            .add(certificate)
            .with_context(|| format!("unusable authority in {}", path.display()))?;
    }
    Ok(roots)
}

fn certificates(path: &Path) -> anyhow::Result<Vec<CertificateDer<'static>>> {
    let unreadable = || format!("cannot read certificates from {}", path.display());
    let certificates: Vec<_> = CertificateDer::pem_file_iter(path)
        .with_context(unreadable)?
        .collect::<Result<_, _>>()
        .with_context(unreadable)?;
    if certificates.is_empty() {
        bail!("no certificate in {}", path.display());
    }
    Ok(certificates)
}
