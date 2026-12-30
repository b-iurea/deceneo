//! What `/api/events` says, and how it is framed.

use std::io;

use bytes::Bytes;
use futures_util::Stream;
use http_body_util::StreamBody;
use hyper::body::Frame;
use serde::Serialize;
use serde_json::json;
use tokio::sync::broadcast;
use tokio::sync::broadcast::error::RecvError;

/// One call in flight, as the `inflight` events describe it.
#[derive(Debug, Clone, Serialize)]
pub(super) struct InFlightRequest {
    pub(super) id: String,
    pub(super) model: String,
    pub(super) req_path: String,
    pub(super) method: &'static str,
    pub(super) resp_bytes: u64,
    pub(super) elapsed_ms: u64,
}

/// The payload of an `inflight` message. Like Go's `InFlightRequestsEvent`,
/// it leaves out the fields that are empty (`omitempty`): a snapshot without
/// requests has no `requests`, and only `remove` has an `id`.
#[derive(Serialize)]
struct InFlightEvent {
    operation: &'static str,
    #[serde(skip_serializing_if = "Vec::is_empty")]
    requests: Vec<InFlightRequest>,
    #[serde(skip_serializing_if = "Option::is_none")]
    request: Option<InFlightRequest>,
    #[serde(skip_serializing_if = "String::is_empty")]
    id: String,
}

/// The envelope of every message. `type` comes before `data`, and `data` is a
/// string holding JSON.
#[derive(Serialize)]
struct Envelope<'a> {
    r#type: &'a str,
    data: &'a str,
}

/// A message, framed the way llama-swap writes it: no space after the colons.
fn message(kind: &str, data: &str) -> Bytes {
    let envelope = serde_json::to_string(&Envelope { r#type: kind, data }).unwrap_or_default();
    Bytes::from(format!("event:message\ndata:{envelope}\n\n"))
}

fn inflight(event: &InFlightEvent) -> Bytes {
    message(
        "inflight",
        &serde_json::to_string(event).unwrap_or_default(),
    )
}

pub(super) fn snapshot(requests: Vec<InFlightRequest>) -> Bytes {
    inflight(&InFlightEvent {
        operation: "snapshot",
        requests,
        request: None,
        id: String::new(),
    })
}

pub(super) fn upsert(request: InFlightRequest) -> Bytes {
    inflight(&InFlightEvent {
        operation: "upsert",
        requests: Vec::new(),
        request: Some(request),
        id: String::new(),
    })
}

pub(super) fn remove(id: u64) -> Bytes {
    inflight(&InFlightEvent {
        operation: "remove",
        requests: Vec::new(),
        request: None,
        id: id.to_string(),
    })
}

/// The state of every model, as `stopped`, `starting` or `ready`.
pub(super) fn model_status(models: &[String], loaded: Option<&str>, starting: bool) -> Bytes {
    let states: Vec<_> = models
        .iter()
        .map(|model| {
            let state = match loaded {
                Some(loaded) if loaded == model => {
                    if starting {
                        "starting"
                    } else {
                        "ready"
                    }
                }
                _ => "stopped",
            };
            json!({"id": model, "state": state})
        })
        .collect();
    message("modelStatus", &json!(states).to_string())
}

pub(super) fn pause_changed(paused: bool) -> Bytes {
    // `models` holds those paused one by one, which cannot be done here.
    let data = format!(r#"{{"paused":{paused},"models":{{}}}}"#);
    message("pauseChanged", &data)
}

// A stand-in: readers are expected to ignore what they do not know, so this
// only has to be there.
pub(super) fn ui_config() -> Bytes {
    message("uiConfig", "{}")
}

/// No profile is active.
pub(super) fn profile_changed() -> Bytes {
    message("profileChanged", r#"{"active":null}"#)
}

/// The body of `/api/events`: the `initial` messages, then whatever comes
/// through `updates`.
///
/// A reader that falls so far behind that messages were dropped is not
/// disconnected: it gets a fresh `snapshot` instead, which `resync` makes along
/// with a new subscription taken at the same instant (so nothing older than
/// the snapshot is replayed after it). The stream ends only when the simulator
/// is gone.
pub(super) fn body<R>(
    initial: Vec<Bytes>,
    updates: broadcast::Receiver<Bytes>,
    resync: R,
) -> StreamBody<impl Stream<Item = Result<Frame<Bytes>, io::Error>>>
where
    R: Fn() -> (Bytes, broadcast::Receiver<Bytes>) + Send + 'static,
{
    StreamBody::new(futures_util::stream::unfold(
        (initial.into_iter(), updates, resync),
        |(mut initial, mut updates, resync)| async move {
            let message = match initial.next() {
                Some(message) => message,
                None => match updates.recv().await {
                    Ok(message) => message,
                    Err(RecvError::Lagged(_)) => {
                        let (snapshot, fresh) = resync();
                        updates = fresh;
                        snapshot
                    }
                    Err(RecvError::Closed) => return None,
                },
            };
            Some((Ok(Frame::data(message)), (initial, updates, resync)))
        },
    ))
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use std::pin::pin;

    use http_body_util::BodyExt;

    use super::*;

    fn request(id: &str) -> InFlightRequest {
        InFlightRequest {
            id: id.to_string(),
            model: "m".to_string(),
            req_path: "/v1/chat/completions".to_string(),
            method: "POST",
            resp_bytes: 0,
            elapsed_ms: 0,
        }
    }

    fn text(message: &Bytes) -> String {
        String::from_utf8(message.to_vec()).unwrap()
    }

    /// The next message of the body, or `None` when it has ended.
    async fn next<B>(body: &mut std::pin::Pin<&mut B>) -> Option<String>
    where
        B: hyper::body::Body<Data = Bytes>,
        B::Error: std::fmt::Debug,
    {
        let frame = body.frame().await?.unwrap();
        Some(text(&frame.into_data().ok().unwrap()))
    }

    #[tokio::test]
    async fn a_reader_that_falls_behind_gets_a_fresh_snapshot_and_stays_connected() {
        // Room for 4 messages: ten sent while nobody reads drops six.
        let (updates, reader) = broadcast::channel::<Bytes>(4);
        let resync = {
            let updates = updates.clone();
            move || (snapshot(vec![request("9")]), updates.subscribe())
        };
        let body = body(vec![snapshot(Vec::new())], reader, resync);
        let mut body = pin!(body);

        assert_eq!(
            next(&mut body).await.unwrap(),
            text(&snapshot(Vec::new())),
            "the opening snapshot comes first"
        );
        for id in 0..10 {
            updates.send(remove(id)).unwrap();
        }

        // What was dropped is not guessed at: the state is read again.
        let recovered = next(&mut body).await.unwrap();
        assert_eq!(recovered, text(&snapshot(vec![request("9")])));
        assert!(recovered.contains("snapshot"));

        // Nothing sent before the snapshot is replayed after it, the stream
        // is still open, and new messages arrive as usual.
        updates.send(remove(99)).unwrap();
        assert_eq!(next(&mut body).await.unwrap(), text(&remove(99)));
    }

    #[tokio::test]
    async fn the_stream_ends_when_the_channel_closes() {
        let (updates, reader) = broadcast::channel::<Bytes>(4);
        let body = body(vec![ui_config()], reader, || panic!("nothing was missed"));
        let mut body = pin!(body);
        assert_eq!(next(&mut body).await.unwrap(), text(&ui_config()));
        drop(updates);
        assert!(next(&mut body).await.is_none());
    }
}
