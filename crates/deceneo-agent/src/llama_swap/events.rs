//! What `/api/events` of llama-swap says about the requests in flight.
//!
//! The format is written down in `docs/decisions/0002-llama-swap-api.md`: a
//! stream of server-sent events, each holding `{"type":…,"data":"<JSON as a
//! string>"}`. Of a request only the id is kept: what it says is nobody's
//! business here.

use std::collections::BTreeSet;

use serde::Deserialize;

/// More than any event llama-swap sends (the longest is a `uiConfig`, or a
/// snapshot of many requests with their headers).
const MAX_EVENT: usize = 8 * 1024 * 1024;

/// A message this agent makes use of.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) enum Message {
    /// Every request in flight: replaces all that was known.
    Snapshot(BTreeSet<String>),
    /// A request has arrived or has moved on; several for the same id are
    /// normal.
    Upsert(String),
    Remove(String),
    /// A model was loaded or unloaded: `/running` says which.
    ModelStatus,
}

/// The stream does not say what it should: what is in flight cannot be told.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("unreadable message in /api/events")]
pub(super) struct Malformed;

/// Turns the bytes of the stream into messages, however they are cut.
#[derive(Default)]
pub(super) struct Parser {
    /// The line that has not ended yet.
    line: Vec<u8>,
    /// The `data` of the event that has not ended yet.
    data: Vec<u8>,
}

impl Parser {
    /// The messages completed by `bytes`; those of other types are skipped.
    pub(super) fn feed(&mut self, bytes: &[u8]) -> Result<Vec<Message>, Malformed> {
        let mut messages = Vec::new();
        for piece in bytes.split_inclusive(|byte| *byte == b'\n') {
            if self.line.len() + self.data.len() + piece.len() > MAX_EVENT {
                return Err(Malformed);
            }
            self.line.extend_from_slice(piece);
            if self.line.ends_with(b"\n") {
                let line = std::mem::take(&mut self.line);
                messages.extend(self.end_of_line(line.trim_ascii_end())?);
            }
        }
        Ok(messages)
    }

    fn end_of_line(&mut self, line: &[u8]) -> Result<Option<Message>, Malformed> {
        if line.is_empty() {
            let data = std::mem::take(&mut self.data);
            return read(&data);
        }
        // `event`, `id`, `retry` and comments say nothing that `data` does not.
        if let Some(data) = line.strip_prefix(b"data:") {
            self.data
                .extend_from_slice(data.strip_prefix(b" ").unwrap_or(data));
        }
        Ok(None)
    }
}

/// What every message is wrapped in.
#[derive(Deserialize)]
struct Envelope {
    r#type: String,
    #[serde(default)]
    data: serde_json::Value,
}

/// The data of an `inflight`: the fields that are empty are left out.
#[derive(Deserialize)]
struct InFlight {
    operation: String,
    requests: Option<Vec<Request>>,
    request: Option<Request>,
    id: Option<String>,
}

#[derive(Deserialize)]
struct Request {
    id: String,
}

fn read(data: &[u8]) -> Result<Option<Message>, Malformed> {
    let Ok(envelope) = serde_json::from_slice::<Envelope>(data) else {
        // Nothing this agent knows of, or nothing at all.
        return Ok(None);
    };
    match envelope.r#type.as_str() {
        "modelStatus" => return Ok(Some(Message::ModelStatus)),
        "inflight" => {}
        _ => return Ok(None),
    }
    let data = envelope.data.as_str().ok_or(Malformed)?;
    let event: InFlight = serde_json::from_str(data).map_err(|_| Malformed)?;
    Ok(match event.operation.as_str() {
        "snapshot" => {
            let requests = event.requests.unwrap_or_default();
            let ids = requests.into_iter().map(|request| request.id);
            Some(Message::Snapshot(ids.collect()))
        }
        "upsert" => Some(Message::Upsert(event.request.ok_or(Malformed)?.id)),
        "remove" => Some(Message::Remove(event.id.ok_or(Malformed)?)),
        _ => None,
    })
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use serde_json::json;

    use super::*;

    /// As llama-swap frames it.
    fn event(kind: &str, data: &serde_json::Value) -> String {
        let envelope = json!({"type": kind, "data": data.to_string()});
        format!("event:message\ndata:{envelope}\n\n")
    }

    fn ids(ids: &[&str]) -> BTreeSet<String> {
        ids.iter().map(|id| (*id).to_owned()).collect()
    }

    fn feed(text: &str) -> Result<Vec<Message>, Malformed> {
        Parser::default().feed(text.as_bytes())
    }

    #[test]
    fn the_opening_of_the_stream() {
        let text = [
            event("modelStatus", &json!([{"id": "m", "state": "ready"}])),
            event("uiConfig", &json!({})),
            event("profileChanged", &json!({"active": null})),
            event("pauseChanged", &json!({"paused": false})),
            event("inflight", &json!({"operation": "snapshot", "requests": [
                {"id": "1", "model": "m", "req_path": "/v1/messages", "req_headers": {"a": "b"}},
                {"id": "7"},
            ]})),
        ]
        .concat();
        assert_eq!(
            feed(&text).unwrap(),
            [Message::ModelStatus, Message::Snapshot(ids(&["1", "7"]))]
        );
    }

    #[test]
    fn a_snapshot_without_requests_is_empty() {
        for data in [
            json!({"operation": "snapshot"}),
            json!({"operation": "snapshot", "requests": null}),
            json!({"operation": "snapshot", "requests": []}),
        ] {
            assert_eq!(
                feed(&event("inflight", &data)).unwrap(),
                [Message::Snapshot(ids(&[]))]
            );
        }
    }

    #[test]
    fn arrivals_and_ends() {
        let text = [
            event(
                "inflight",
                &json!({"operation": "upsert", "request": {"id": "3"}}),
            ),
            event("inflight", &json!({"operation": "remove", "id": "3"})),
        ]
        .concat();
        let expected = [
            Message::Upsert("3".to_owned()),
            Message::Remove("3".to_owned()),
        ];
        assert_eq!(feed(&text).unwrap(), expected);

        // Cut anywhere, it reads the same.
        for size in 1..12 {
            let mut parser = Parser::default();
            let mut messages = Vec::new();
            for bytes in text.as_bytes().chunks(size) {
                messages.extend(parser.feed(bytes).unwrap());
            }
            assert_eq!(messages, expected, "in pieces of {size}");
        }
    }

    #[test]
    fn other_forms_of_the_same_event() {
        let envelope = r#"{"type":"inflight","data":"{\"operation\":\"remove\",\"id\":\"3\"}"}"#;
        for text in [
            format!("data: {envelope}\n\n"),
            format!("event: message\r\ndata: {envelope}\r\n\r\n"),
            format!(": a comment\nid: 5\nretry: 100\ndata:{envelope}\n\n"),
        ] {
            assert_eq!(
                feed(&text).unwrap(),
                [Message::Remove("3".to_owned())],
                "{text:?}"
            );
        }
    }

    #[test]
    fn what_is_not_known_is_skipped() {
        let text = [
            event("logData", &json!("any text")),
            "data:{\"type\":\"new\",\"data\":{\"not\":\"a string\"}}\n\n".to_owned(),
            event("inflight", &json!({"operation": "teleport", "id": "3"})),
            "data:not json\n\n".to_owned(),
        ]
        .concat();
        assert_eq!(feed(&text).unwrap(), []);
    }

    #[test]
    fn an_inflight_that_cannot_be_read_is_an_error() {
        // Skipping it would leave a wrong count behind.
        for text in [
            "data:{\"type\":\"inflight\",\"data\":\"{\"}\n\n".to_owned(),
            "data:{\"type\":\"inflight\",\"data\":7}\n\n".to_owned(),
            event("inflight", &json!({"operation": "upsert"})),
            event("inflight", &json!({"operation": "remove"})),
        ] {
            assert_eq!(feed(&text), Err(Malformed), "{text:?}");
        }
        let endless = "x".repeat(MAX_EVENT + 1);
        assert_eq!(feed(&endless), Err(Malformed));
    }
}
