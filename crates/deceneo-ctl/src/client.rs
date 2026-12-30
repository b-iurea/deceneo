//! Requests to the control API.

use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::time::Duration;

use anyhow::{Context, anyhow, bail};
use http_body_util::{BodyExt, Full, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, HOST, HeaderValue};
use hyper::{Method, Request, Uri};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::{Instant, timeout_at};

use crate::cli::Access;
use crate::files::{self, Shared};
use crate::show;

/// Longer than the gateway waits for its own database.
const TIMEOUT: Duration = Duration::from_secs(20);
/// Far above the longest list.
const MAX_ANSWER: usize = 16 * 1024 * 1024;

/// Why a request has no good answer.
#[derive(Debug, thiserror::Error)]
pub enum Unanswered {
    /// It has not left, or the gateway has said no: nothing has happened.
    #[error("{0:#}")]
    Refused(anyhow::Error),
    /// It may have arrived, and what has become of it is not known.
    #[error("{0:#}")]
    Lost(anyhow::Error),
}

use Unanswered::{Lost, Refused};

pub struct Control {
    address: SocketAddr,
    authorization: HeaderValue,
}

impl Control {
    pub fn new(access: &Access) -> anyhow::Result<Self> {
        let address = address(&access.gateway).context("--gateway")?;
        let file = access.token_file.as_deref().context(
            "where is the token of the control API? Say it with --token-file or DECENEO_TOKEN_FILE",
        )?;
        let token = files::read(file, Shared::Group)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|_| anyhow!("{} does not hold a token", file.display()))?;
        authorization.set_sensitive(true);
        Ok(Self {
            address,
            authorization,
        })
    }

    pub async fn get(&self, path: &str) -> anyhow::Result<Value> {
        self.get_within(path, TIMEOUT).await
    }

    /// Waits for the answer no longer than `limit`.
    pub async fn get_within(&self, path: &str, limit: Duration) -> anyhow::Result<Value> {
        Ok(self.ask(Method::GET, path, String::new(), limit).await?)
    }

    pub async fn post(&self, path: &str, body: &Value) -> anyhow::Result<Value> {
        Ok(self.send(path, body, TIMEOUT).await?)
    }

    pub async fn delete(&self, path: &str) -> anyhow::Result<Value> {
        let answer = self.ask(Method::DELETE, path, String::new(), TIMEOUT);
        Ok(answer.await?)
    }

    /// Like [`post`](Self::post), for whoever must know whether the request may
    /// have arrived.
    pub async fn send(
        &self,
        path: &str,
        body: &Value,
        limit: Duration,
    ) -> Result<Value, Unanswered> {
        self.ask(Method::POST, path, body.to_string(), limit).await
    }

    async fn ask(
        &self,
        method: Method,
        path: &str,
        body: String,
        limit: Duration,
    ) -> Result<Value, Unanswered> {
        let limit = limit.min(TIMEOUT);
        let deadline = Instant::now() + limit;
        let late = || anyhow!("no answer in {} seconds", limit.as_secs());
        let asked = async {
            let request = self.request(method, path, body).map_err(Refused)?;
            let stream = timeout_at(deadline, TcpStream::connect(self.address))
                .await
                .map_err(|_| Refused(late()))?
                .map_err(|error| Refused(anyhow!(error).context("cannot be reached")))?;
            timeout_at(deadline, exchange(stream, request))
                .await
                .unwrap_or_else(|_| Err(Lost(late())))
        };
        let whose = format!("the gateway at {}", self.address);
        asked.await.map_err(|error| match error {
            Refused(error) => Refused(error.context(whose)),
            Lost(error) => Lost(error.context(whose)),
        })
    }

    fn request(
        &self,
        method: Method,
        path: &str,
        body: String,
    ) -> anyhow::Result<Request<Full<Bytes>>> {
        Ok(Request::builder()
            .method(method)
            .uri(path)
            .header(HOST, self.address.to_string())
            .header(AUTHORIZATION, self.authorization.clone())
            .header(CONTENT_TYPE, "application/json")
            .body(Full::new(Bytes::from(body)))?)
    }
}

async fn exchange(stream: TcpStream, request: Request<Full<Bytes>>) -> Result<Value, Unanswered> {
    let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
        .await
        .map_err(|error| Refused(error.into()))?;
    // It ends with the answer, or with the program.
    let connection = tokio::spawn(connection);
    // From here on it may have arrived.
    let response = sender.send_request(request).await;
    let response = response.map_err(|error| Lost(error.into()))?;
    let status = response.status();
    let body = Limited::new(response.into_body(), MAX_ANSWER)
        .collect()
        .await;
    connection.abort();
    let answer = body
        .map_err(|error| anyhow!("the answer broke off: {error}"))
        .and_then(|body| {
            serde_json::from_slice::<Value>(&body.to_bytes())
                .with_context(|| format!("not a control API: status {status}"))
        });
    if status.is_success() {
        return answer.map_err(Lost);
    }
    // A refusal is one even if its reason is lost.
    let message = answer.as_ref().ok().and_then(|answer| {
        let message = answer.pointer("/error/message")?;
        message.as_str()
    });
    Err(Refused(match message {
        Some(message) => anyhow!("{}", show::clean(message)),
        None => anyhow!("refused without a reason: status {status}"),
    }))
}

/// Only this machine: the token would travel in clear.
fn address(url: &str) -> anyhow::Result<SocketAddr> {
    let uri: Uri = url.parse().context("is not an address")?;
    if uri.scheme_str() != Some("http") || !matches!(uri.path(), "" | "/") || uri.query().is_some()
    {
        bail!("must be like http://127.0.0.1:7080");
    }
    let host = uri.host().unwrap_or_default();
    let ip: Option<IpAddr> = match host {
        "localhost" => Some(Ipv4Addr::LOCALHOST.into()),
        _ => host
            .trim_start_matches('[')
            .trim_end_matches(']')
            .parse()
            .ok(),
    };
    match ip {
        Some(ip) if ip.is_loopback() => Ok(SocketAddr::new(ip, uri.port_u16().unwrap_or(80))),
        _ => bail!(
            "must be on this machine, because the token travels in clear. From another one: \
             ssh -L 7080:127.0.0.1:7080 <the machine of the gateway>"
        ),
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn the_token_goes_to_this_machine_alone() {
        for (url, expected) in [
            ("http://127.0.0.1:7080", "127.0.0.1:7080"),
            ("http://127.0.0.1:7080/", "127.0.0.1:7080"),
            ("http://localhost:81", "127.0.0.1:81"),
            ("http://[::1]:7080", "[::1]:7080"),
            ("http://127.0.0.1", "127.0.0.1:80"),
        ] {
            assert_eq!(address(url).unwrap().to_string(), expected);
        }
        for url in [
            "http://192.0.2.4:7080",
            "http://gateway.lan:7080",
            "http://localhost.example.com:7080",
            "http://127.0.0.1.example.com:7080",
            "http://127.0.0.1@example.com:7080",
            "https://127.0.0.1:7080",
            "127.0.0.1:7080",
            "http://127.0.0.1:7080/control",
            "http://127.0.0.1:7080/?a",
            "",
        ] {
            assert!(address(url).is_err(), "{url}");
        }
    }
}
