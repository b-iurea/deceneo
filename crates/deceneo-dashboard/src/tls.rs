//! TLS towards the browsers: rustls with `ring`, version 1.3 alone, like the
//! rest of the project.
//!
//! Certificate and key are read once, at the start. No error repeats what a file
//! says.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, anyhow, bail};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{ServerConfig, crypto};

use crate::files::read_secret;

/// `certificate` is a PEM file: the certificate of the dashboard, followed by
/// its chain if there is one.
pub(crate) fn config(certificate: &Path, key: &Path) -> anyhow::Result<Arc<ServerConfig>> {
    let unreadable = || format!("cannot read certificates from {}", certificate.display());
    let chain: Vec<_> = CertificateDer::pem_file_iter(certificate)
        .with_context(unreadable)?
        .collect::<Result<_, _>>()
        .with_context(unreadable)?;
    if chain.is_empty() {
        bail!("no certificate in {}", certificate.display());
    }
    let private = PrivateKeyDer::from_pem_slice(read_secret(key)?.as_bytes())
        .map_err(|_| anyhow!("no usable private key in {}", key.display()))?;
    let mut config = ServerConfig::builder_with_provider(provider())
        .with_protocol_versions(&[&TLS13])?
        .with_no_client_auth()
        .with_single_cert(chain, private)
        .with_context(|| {
            format!(
                "the certificate in {} and the key in {} do not go together",
                certificate.display(),
                key.display()
            )
        })?;
    // The only protocol spoken here, said aloud: a browser prefers HTTP/2.
    config.alpn_protocols = vec![b"http/1.1".to_vec()];
    Ok(Arc::new(config))
}

fn provider() -> Arc<crypto::CryptoProvider> {
    #[expect(
        deprecated,
        reason = "deprecated for lack of post-quantum key exchange; the project uses `ring` because the alternative complicates the static build (docs/decisions/0003-agent.md)"
    )]
    let provider = crypto::ring::default_provider();
    Arc::new(provider)
}
