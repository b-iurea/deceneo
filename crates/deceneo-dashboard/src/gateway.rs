//! Questions to the control API of the gateway. Only `GET`, and only the paths
//! of [`Question`]: nothing a browser says gets here.

use std::net::SocketAddr;
use std::path::Path;
use std::time::Duration;

use anyhow::anyhow;
use http_body_util::{BodyExt, Empty, Limited};
use hyper::body::Bytes;
use hyper::header::{AUTHORIZATION, HOST, HeaderValue};
use hyper::{Method, Request, StatusCode};
use hyper_util::rt::TokioIo;
use serde_json::Value;
use tokio::net::TcpStream;
use tokio::time::timeout;

use crate::files::read_secret;

/// A little longer than the gateway waits for its own scheduler before it says
/// that it has stopped.
const TIMEOUT: Duration = Duration::from_secs(3);
/// Far above the longest answer to these questions.
const MAX_ANSWER: usize = 4 * 1024 * 1024;

/// Everything this program ever asks.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Question {
    Nodes,
    Calls,
    Sessions,
    Commands,
    Telemetry,
    Health,
}

impl Question {
    fn path(self) -> &'static str {
        match self {
            Self::Nodes => "/control/v1/nodes",
            Self::Calls => "/control/v1/calls?limit=50",
            Self::Sessions => "/control/v1/sessions?limit=10",
            Self::Commands => "/control/v1/commands?limit=10",
            Self::Telemetry => "/control/v1/telemetry",
            Self::Health => "/healthz",
        }
    }
}

/// Why a question has no good answer.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Trouble {
    /// Nobody is listening, or the connection broke off.
    Unreachable,
    TimedOut,
    /// Something answered, and not as a control API does.
    BrokenAnswer,
    /// The gateway said no: its own word for the reason.
    Refused(String),
}

impl Trouble {
    /// A snake_case word, which the page turns into a sentence.
    pub(crate) fn word(&self) -> &str {
        match self {
            Self::Unreachable => "unreachable",
            Self::TimedOut => "timeout",
            Self::BrokenAnswer => "broken_answer",
            Self::Refused(word) => word,
        }
    }

    /// Whether there is somebody at the other end.
    pub(crate) fn is_silence(&self) -> bool {
        matches!(self, Self::Unreachable | Self::TimedOut)
    }
}

pub(crate) struct Gateway {
    address: SocketAddr,
    authorization: HeaderValue,
}

impl Gateway {
    pub(crate) fn new(address: SocketAddr, token_file: &Path) -> anyhow::Result<Self> {
        let token = read_secret(token_file)?;
        let mut authorization = HeaderValue::from_str(&format!("Bearer {}", token.trim()))
            .map_err(|_| anyhow!("{} does not hold a token", token_file.display()))?;
        // Not even with `{:?}` is it printed.
        authorization.set_sensitive(true);
        Ok(Self {
            address,
            authorization,
        })
    }

    pub(crate) async fn ask(&self, question: Question) -> Result<Value, Trouble> {
        let (status, body) = timeout(TIMEOUT, self.exchange(question))
            .await
            .map_err(|_| Trouble::TimedOut)??;
        let answer: Value = serde_json::from_slice(&body).map_err(|_| Trouble::BrokenAnswer)?;
        // A gateway in trouble says so with a 503, and says which.
        let is_health = question == Question::Health && answer.get("status").is_some();
        if status.is_success() || is_health {
            return Ok(answer);
        }
        let word = answer.pointer("/error/code").and_then(Value::as_str);
        Err(match word {
            Some(word) if is_word(word) => Trouble::Refused(word.to_owned()),
            _ => Trouble::BrokenAnswer,
        })
    }

    async fn exchange(&self, question: Question) -> Result<(StatusCode, Bytes), Trouble> {
        let request = Request::builder()
            .method(Method::GET)
            .uri(question.path())
            .header(HOST, self.address.to_string())
            .header(AUTHORIZATION, self.authorization.clone())
            .body(Empty::<Bytes>::new())
            .map_err(|_| Trouble::BrokenAnswer)?;
        let stream = TcpStream::connect(self.address)
            .await
            .map_err(|_| Trouble::Unreachable)?;
        let (mut sender, connection) = hyper::client::conn::http1::handshake(TokioIo::new(stream))
            .await
            .map_err(|_| Trouble::Unreachable)?;
        let answer = async {
            let response = sender.send_request(request).await.map_err(|error| {
                if error.is_parse() {
                    Trouble::BrokenAnswer
                } else {
                    Trouble::Unreachable
                }
            })?;
            let status = response.status();
            let body = Limited::new(response.into_body(), MAX_ANSWER);
            let body = body.collect().await.map_err(|_| Trouble::BrokenAnswer)?;
            Ok((status, body.to_bytes()))
        };
        // Not in a task of its own: it goes when nobody waits for the answer any
        // more. It may end first, and what it has read is still delivered.
        let connection = async {
            let _ = connection.await;
            std::future::pending().await
        };
        tokio::select! {
            answer = answer => answer,
            never = connection => never,
        }
    }
}

/// The words of the control API are short and in snake_case. Anything else is
/// not repeated: a token, in particular, is longer than this.
fn is_word(text: &str) -> bool {
    (1..32).contains(&text.len())
        && text
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte == b'_')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_words_are_repeated() {
        for word in ["database_unavailable", "invalid_token", "x"] {
            assert!(is_word(word), "{word}");
        }
        for text in [
            "",
            "two words",
            "Upper",
            "<b>",
            "0123456789abcdef0123456789abcdef",
            "a_word_that_is_as_long_as_a_token",
        ] {
            assert!(!is_word(text), "{text}");
        }
    }
}
