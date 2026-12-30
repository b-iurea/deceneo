//! The few HTTP requests the agent makes to llama-swap, one connection each.

use std::collections::{BTreeSet, VecDeque};
use std::io;
use std::path::Path;
use std::time::Duration;

use anyhow::Context;
use deceneo_proto::LoadedModel;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::{Bytes, Incoming};
use hyper::header::{AUTHORIZATION, HOST, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde::Deserialize;
use tokio::time::{Instant, timeout, timeout_at};

use super::events::{Malformed, Message, Parser};
use crate::net::Endpoint;
use crate::task::AbortOnDrop;

/// `/running` also holds the command line of every model.
const MAX_BODY: usize = 4 * 1024 * 1024;

/// Why there is no usable answer.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub(super) enum Error {
    #[error("no connection: {0}")]
    Connection(String),
    #[error("no answer in {} ms", .0.as_millis())]
    Timeout(Duration),
    #[error("the connection was closed without an answer")]
    Closed,
    /// It is there, and says no: a wrong key, most likely.
    #[error("refused with status {0}")]
    Refused(StatusCode),
    /// It is there, and says something else.
    #[error("unreadable answer: {0}")]
    Unreadable(String),
}

impl Error {
    /// Whether somebody is there. If so it may be serving others.
    pub(super) fn is_answer(&self) -> bool {
        match self {
            Self::Connection(_) | Self::Timeout(_) | Self::Closed => false,
            Self::Refused(_) | Self::Unreadable(_) => true,
        }
    }

    fn unreadable(error: &dyn std::error::Error) -> Self {
        Self::Unreadable(error.to_string())
    }
}

impl From<Malformed> for Error {
    fn from(error: Malformed) -> Self {
        Self::unreadable(&error)
    }
}

#[derive(Clone)]
pub(super) struct Client {
    endpoint: Endpoint,
    /// `Bearer <key>`, marked as sensitive so that nothing prints it.
    authorization: Option<HeaderValue>,
    limit: Duration,
    pause_limit: Duration,
}

/// The answer, and the task that feeds it: the connection is closed when this
/// is dropped.
struct Answer {
    body: Incoming,
    connection: AbortOnDrop,
}

impl Client {
    /// `limit` is for every request, `pause_limit` for the one that stops the
    /// model.
    pub(super) fn new(
        endpoint: Endpoint,
        api_key_file: Option<&Path>,
        limit: Duration,
        pause_limit: Duration,
    ) -> anyhow::Result<Self> {
        let authorization = api_key_file.map(authorization).transpose()?;
        Ok(Self {
            endpoint,
            authorization,
            limit,
            pause_limit,
        })
    }

    /// `GET /running`.
    pub(super) async fn running(&self) -> Result<Vec<LoadedModel>, Error> {
        #[derive(Deserialize)]
        struct Running {
            running: Vec<Model>,
        }
        #[derive(Deserialize)]
        struct Model {
            model: String,
            state: String,
        }
        let body = self.whole(Method::GET, "/running", self.limit).await?;
        let running: Running = serde_json::from_slice(&body)
            .map_err(|_| Error::Unreadable("not a list of models".to_owned()))?;
        let models = running.running.into_iter().map(|model| LoadedModel {
            name: model.model,
            state: model.state,
        });
        Ok(models.collect())
    }

    /// Returns when llama-swap has stopped every model.
    pub(super) async fn pause(&self) -> Result<(), Error> {
        self.whole(Method::POST, "/api/models/pause", self.pause_limit)
            .await
            .map(|_| ())
    }

    pub(super) async fn resume(&self) -> Result<(), Error> {
        self.whole(Method::POST, "/api/models/resume", self.limit)
            .await
            .map(|_| ())
    }

    /// Opens `/api/events` and reads it up to the snapshot: the ids of the
    /// requests in flight at this moment, and the stream of what comes next.
    ///
    /// Once the headers have come somebody is there: a snapshot that does not
    /// follow in time, because the format has changed for example, is an answer
    /// that cannot be read and not silence.
    pub(super) async fn events(&self) -> Result<(Events, BTreeSet<String>), Error> {
        let deadline = Instant::now() + self.limit;
        let answer = in_time(self.limit, self.send(Method::GET, "/api/events")).await?;
        let mut events = Events {
            answer,
            parser: Parser::default(),
            messages: VecDeque::new(),
        };
        let snapshot = async {
            loop {
                // The other messages at the opening say what `/running` says.
                if let Message::Snapshot(ids) = events.next().await? {
                    return Ok(ids);
                }
            }
        };
        let ids = timeout_at(deadline, snapshot).await.unwrap_or_else(|_| {
            let limit = self.limit.as_millis();
            Err(Error::Unreadable(format!("no snapshot in {limit} ms")))
        })?;
        Ok((events, ids))
    }

    async fn whole(&self, method: Method, path: &str, limit: Duration) -> Result<Bytes, Error> {
        let exchange = async {
            let answer = self.send(method, path).await?;
            let body = Limited::new(answer.body, MAX_BODY).collect().await;
            drop(answer.connection);
            // Too long, or cut.
            body.map(|body| body.to_bytes())
                .map_err(|error| Error::unreadable(error.as_ref()))
        };
        in_time(limit, exchange).await
    }

    /// Sends a request without a body, up to the headers of a good answer.
    async fn send(&self, method: Method, path: &str) -> Result<Answer, Error> {
        let address = &self.endpoint.address;
        let mut request = Request::builder()
            .method(method)
            .uri(format!("{}{path}", address.path))
            .header(HOST, address.authority.as_str());
        if let Some(authorization) = &self.authorization {
            request = request.header(AUTHORIZATION, authorization);
        }
        let request = request
            .body(Empty::<Bytes>::new())
            .map_err(|error| Error::Connection(error.to_string()))?;
        let stream = self.endpoint.connect().await.map_err(|error| {
            // What rustls says of a certificate it does not accept, or of
            // something that does not speak TLS.
            if error.kind() == io::ErrorKind::InvalidData {
                Error::unreadable(&error)
            } else {
                Error::Connection(error.to_string())
            }
        })?;
        let (mut sender, driver) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|error| Error::Connection(error.to_string()))?;
        let connection = AbortOnDrop::spawn(async move {
            // How it ended shows in the answer.
            let _ = driver.await;
        });
        let answer = sender.send_request(request).await.map_err(|error| {
            if error.is_parse() {
                Error::unreadable(&error)
            } else {
                Error::Closed
            }
        })?;
        if !answer.status().is_success() {
            return Err(Error::Refused(answer.status()));
        }
        Ok(Answer {
            body: answer.into_body(),
            connection,
        })
    }
}

async fn in_time<T>(
    limit: Duration,
    work: impl Future<Output = Result<T, Error>>,
) -> Result<T, Error> {
    timeout(limit, work)
        .await
        .unwrap_or(Err(Error::Timeout(limit)))
}

/// Reads the API key. An error never shows what the file says.
fn authorization(path: &Path) -> anyhow::Result<HeaderValue> {
    let key = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the API key in {}", path.display()))?;
    let key = key.trim();
    let value = (!key.is_empty())
        .then(|| HeaderValue::from_str(&format!("Bearer {key}")).ok())
        .flatten();
    let mut value = value.with_context(|| format!("no usable API key in {}", path.display()))?;
    value.set_sensitive(true);
    Ok(value)
}

/// An open `/api/events`.
pub(super) struct Events {
    answer: Answer,
    parser: Parser,
    messages: VecDeque<Message>,
}

impl Events {
    /// The next message. Nothing is lost if the wait is given up.
    pub(super) async fn next(&mut self) -> Result<Message, Error> {
        loop {
            if let Some(message) = self.messages.pop_front() {
                return Ok(message);
            }
            let frame = self.answer.body.frame().await;
            let Some(Ok(frame)) = frame else {
                return Err(Error::Unreadable("the events ended".to_owned()));
            };
            if let Some(bytes) = frame.data_ref() {
                self.messages.extend(self.parser.feed(bytes)?);
            }
        }
    }
}
