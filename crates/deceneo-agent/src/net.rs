//! Opens a connection to a host, encrypted or not.

use std::io;
use std::sync::Arc;

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio_rustls::TlsConnector;
use tokio_rustls::rustls::ClientConfig;
use tokio_rustls::rustls::pki_types::ServerName;

use crate::settings::Address;

pub(crate) trait Stream: AsyncRead + AsyncWrite + Send + Unpin {}
impl<T: AsyncRead + AsyncWrite + Send + Unpin> Stream for T {}

/// A place to connect to.
#[derive(Clone)]
pub(crate) struct Endpoint {
    pub(crate) address: Address,
    tls: Option<(TlsConnector, ServerName<'static>)>,
}

impl Endpoint {
    /// `tls` is used if the address asks for it, and is then required.
    pub(crate) fn new(address: Address, tls: Option<Arc<ClientConfig>>) -> anyhow::Result<Self> {
        let tls = match (address.secure, tls) {
            (false, _) => None,
            (true, Some(config)) => {
                let name = ServerName::try_from(address.host.clone())?;
                Some((TlsConnector::from(config), name))
            }
            (true, None) => anyhow::bail!("an encrypted connection needs its settings"),
        };
        Ok(Self { address, tls })
    }

    /// Not limited in time: that is for the caller.
    pub(crate) async fn connect(&self) -> io::Result<Box<dyn Stream>> {
        let stream = TcpStream::connect((self.address.host.as_str(), self.address.port)).await?;
        // The messages are small and somebody waits for each of them.
        stream.set_nodelay(true)?;
        Ok(match &self.tls {
            None => Box::new(stream),
            Some((connector, name)) => Box::new(connector.connect(name.clone(), stream).await?),
        })
    }
}
