//! TLS towards the gateway and towards llama-swap: rustls with `ring`, and
//! never the authorities the system trusts. Each side is checked against the
//! one authority named in the settings, so a certificate that any public
//! authority would issue is worth nothing here.
//!
//! The private key is read from its file when the agent starts and is held by
//! rustls alone: no error and no log line repeats what the file says.

use std::path::Path;
use std::sync::Arc;

use anyhow::{Context, bail};
use tokio_rustls::rustls::pki_types::pem::PemObject;
use tokio_rustls::rustls::pki_types::{CertificateDer, PrivateKeyDer};
use tokio_rustls::rustls::version::TLS13;
use tokio_rustls::rustls::{ClientConfig, ConfigBuilder, RootCertStore, crypto};

use crate::settings::TlsFiles;

/// To the gateway, which checks the certificate of the node.
pub(crate) fn to_gateway(files: &TlsFiles) -> anyhow::Result<Arc<ClientConfig>> {
    let chain = certificates(&files.cert)?;
    let key = PrivateKeyDer::from_pem_file(&files.key)
        .map_err(|_| anyhow::anyhow!("no usable private key in {}", files.key.display()))?;
    let config = trusting(&files.ca)?
        .with_client_auth_cert(chain, key)
        .context("the certificate of the node and its key do not go together")?;
    Ok(Arc::new(config))
}

/// To llama-swap, which knows the agent by its API key.
pub(crate) fn to_llama_swap(ca: &Path) -> anyhow::Result<Arc<ClientConfig>> {
    Ok(Arc::new(trusting(ca)?.with_no_client_auth()))
}

fn trusting(
    ca: &Path,
) -> anyhow::Result<ConfigBuilder<ClientConfig, tokio_rustls::rustls::client::WantsClientCert>> {
    let mut roots = RootCertStore::empty();
    for certificate in certificates(ca)? {
        roots
            .add(certificate)
            .with_context(|| format!("unusable authority in {}", ca.display()))?;
    }
    #[expect(
        deprecated,
        reason = "deprecated for lack of post-quantum key exchange; the project uses `ring` because the alternative complicates the static build (docs/decisions/0003-agent.md)"
    )]
    let provider = Arc::new(crypto::ring::default_provider());
    Ok(ClientConfig::builder_with_provider(provider)
        // Said aloud: built together with the gateway, whose HTTP client brings
        // 1.2 along, the defaults would allow it here too.
        .with_protocol_versions(&[&TLS13])?
        .with_root_certificates(roots))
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
