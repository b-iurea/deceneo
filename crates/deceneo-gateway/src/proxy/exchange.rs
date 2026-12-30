//! One call and its answer.

#[cfg(test)]
mod tests;

use std::future::Future;
use std::io;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use axum::body::Body;
use axum::http::{HeaderMap, HeaderName, HeaderValue, StatusCode, header};
use axum::response::Response;
use bytes::Bytes;
use deceneo_proto::{GatewayConfig, ModelId, NodeId};
use futures_util::stream;
use serde_json::{Value, json};
use tokio::sync::watch;
use tokio::time::{Instant, sleep_until, timeout};

use super::failure::{Failure, refusal_message, request_refused};
use super::headers::{for_client, for_client_stream, for_node, is_event_stream};
use super::keys::NodeKeys;
use super::loading::loading_pieces;
use super::replace_model;
use crate::errors::{code, error_event, error_response};
use crate::scheduler::{Release, Ticket, WaitFailure, WaitState};
use crate::store::Outcome;
use crate::usage::{ApiFlavor, Usage, UsageTap};

/// How much of an engine's refusal is read to find its message.
const MAX_REFUSAL: usize = 16 * 1024;

/// How much of a stream is held back until its first event is whole, with the
/// comments before it: an engine sends a few bytes of them every half a minute.
const MAX_HELD: usize = 64 * 1024;

const X_MODEL: HeaderName = HeaderName::from_static("x-deceneo-model");
const X_NODE: HeaderName = HeaderName::from_static("x-deceneo-node");
const X_CALL: HeaderName = HeaderName::from_static("x-deceneo-call");

/// What the exchange needs to know of a call.
pub(crate) struct Request {
    /// The id of the call, for the client.
    pub(crate) id: String,
    pub(crate) flavor: ApiFlavor,
    /// The client wants a stream, and the path can give one.
    pub(crate) streaming: bool,
    /// Path and query.
    pub(crate) target: String,
    /// As the client sent them.
    pub(crate) headers: HeaderMap,
    /// The name the client asked for, and the model it stands for.
    pub(crate) requested: String,
    pub(crate) model: ModelId,
    /// With `sent_as` as its model already.
    pub(crate) body: Bytes,
    pub(crate) sent_as: String,
    /// What the call keeps for as long as it lasts.
    pub(crate) _held: Box<dyn Send>,

    pub(crate) http: reqwest::Client,
    pub(crate) node_keys: NodeKeys,
    pub(crate) config: watch::Receiver<Arc<GatewayConfig>>,
    pub(crate) commit_stream_after: Duration,
    pub(crate) status_interval: Duration,
    pub(crate) refusal_timeout: Duration,
}

type Sending = Pin<Box<dyn Future<Output = reqwest::Result<reqwest::Response>> + Send>>;

/// Where the call is, seen from here.
enum Stage {
    /// In the queue.
    Queued,
    /// Sent to the node: the answer has not begun.
    Sent(NodeId, Sending),
    /// The headers of a streamed answer have arrived, and not one whole event.
    /// Nothing is lost yet if the call is taken back. The bytes are comments,
    /// which engines send to keep the connection open while they read a long
    /// prompt, and the beginning of an event: they go to the client with the
    /// answer. What llama-swap says while it loads the model does not wait, and
    /// is not here.
    Headed(NodeId, reqwest::Response, Vec<u8>),
    /// The answer belongs to the client. The bytes are the first ones, if they
    /// have been read already.
    Passing(reqwest::Response, Option<Bytes>),
    Over,
}

/// What the client can be told next, before the answer begins.
enum Step {
    /// The state of the wait has changed.
    Status,
    /// The time given has come.
    Alarm,
    /// llama-swap says that it is loading the model: `loading` has its words.
    /// The answer has not begun.
    Loading,
    /// The answer begins, and is the client's: the stage is `Passing`.
    Answer(NodeId),
    Failed(Failure),
}

/// One call, from the queue to the last byte of its answer. Dropping it at
/// any point ends the call and frees everything it holds.
pub(crate) struct Exchange {
    request: Request,
    ticket: Ticket,
    stage: Stage,
    /// What the comments in the stream say.
    state: &'static str,
    state_node: Option<NodeId>,
    /// When the next comment is due.
    next_comment: Instant,
    /// What llama-swap has said of the loading, for the client to read next.
    loading: Bytes,
    /// The client is reading an event stream: errors go in it.
    in_band: bool,
    /// The status of the answer being passed on, and the bytes it still has,
    /// if the engine has said how many they are.
    status: StatusCode,
    left: Option<u64>,
    /// That answer is an event stream, and not a refusal.
    is_stream: bool,
    /// The last bytes passed on, to know whether an event has been left open.
    tail: [u8; 4],
    tap: UsageTap,
}

impl Exchange {
    pub(crate) fn new(request: Request, ticket: Ticket) -> Self {
        Self {
            tap: UsageTap::new(request.flavor, false),
            request,
            ticket,
            stage: Stage::Queued,
            state: "queued",
            state_node: None,
            next_comment: Instant::now(),
            loading: Bytes::new(),
            in_band: false,
            status: StatusCode::OK,
            left: None,
            is_stream: false,
            tail: *b"\n\n\n\n",
        }
    }

    /// Serves the call. A stream that has nothing to show for
    /// `commit_stream_after` starts all the same, with the state of the wait
    /// in comments, and so does one in which llama-swap says that it is loading
    /// the model; any other answer starts when the engine's does.
    pub(crate) async fn respond(mut self) -> Response {
        let commit_after = self.request.commit_stream_after;
        let commit = (self.request.streaming).then(|| Instant::now() + commit_after);
        loop {
            match self.advance(commit).await {
                Step::Status => {}
                Step::Alarm | Step::Loading => return self.commit(),
                Step::Answer(node) => return self.pass_on(&node),
                Step::Failed(failure) => {
                    let mut response = error_response(
                        self.request.flavor,
                        failure.status(),
                        failure.code(),
                        failure.message(),
                    );
                    self.sign(response.headers_mut(), None);
                    return response;
                }
            }
        }
    }

    /// Goes on until there is something to tell the client, or until `alarm`.
    /// Not to be given up on in the middle, except by dropping `self`.
    async fn advance(&mut self, alarm: Option<Instant>) -> Step {
        enum Event {
            State(Option<WaitState>),
            Alarm,
            Head(reqwest::Result<reqwest::Response>),
            Chunk(reqwest::Result<Option<Bytes>>),
        }
        loop {
            let ticket = &mut self.ticket;
            // What the scheduler says comes first: if the call has been taken
            // back, what the node says does not count any more.
            let event = match &mut self.stage {
                Stage::Queued => tokio::select! {
                    biased;
                    state = ticket.next() => Event::State(state),
                    () = at(alarm) => Event::Alarm,
                },
                Stage::Sent(_, answer) => tokio::select! {
                    biased;
                    state = ticket.next() => Event::State(state),
                    head = answer => Event::Head(head),
                    () = at(alarm) => Event::Alarm,
                },
                Stage::Headed(_, response, _) => tokio::select! {
                    biased;
                    state = ticket.next() => Event::State(state),
                    chunk = response.chunk() => Event::Chunk(chunk),
                    () = at(alarm) => Event::Alarm,
                },
                // Not a wait any more; the callers do not ask.
                Stage::Passing(..) | Stage::Over => return Step::Failed(Failure::Stopping),
            };
            match event {
                Event::Alarm => return Step::Alarm,
                Event::State(None) => {
                    self.stage = Stage::Over;
                    return Step::Failed(Failure::Stopping);
                }
                Event::State(Some(WaitState::Failed(failure))) => {
                    self.stage = Stage::Over;
                    return Step::Failed(Failure::Wait(failure));
                }
                Event::State(Some(state)) => {
                    if self.follow(state) {
                        return Step::Status;
                    }
                }
                Event::Head(Ok(response)) => {
                    if let Some(step) = self.head_received(response).await {
                        return step;
                    }
                }
                Event::Chunk(Ok(Some(bytes))) => {
                    if let Some(step) = self.content_received(&bytes).await {
                        return step;
                    }
                }
                Event::Chunk(Ok(None)) => {
                    if let Some(step) = self.content_over().await {
                        return step;
                    }
                }
                Event::Head(Err(error)) | Event::Chunk(Err(error)) => {
                    // The address in the error is the node's: it is in the
                    // configuration, and has no place in a log line.
                    let connect = error.is_connect();
                    let error = error.without_url();
                    tracing::warn!(call = %self.request.id, %error, connect, "connection to the node failed");
                    self.let_go(Release::ConnectionFailed);
                }
            }
        }
    }

    /// Acts on what the scheduler says of the wait. True if the client should
    /// hear of it.
    fn follow(&mut self, state: WaitState) -> bool {
        let (word, node) = match state {
            WaitState::Queued | WaitState::Failed(_) => ("queued", None),
            WaitState::TakenBack { .. } => {
                // Whatever the stage: the attempt may have come and gone before
                // anything was sent, and the scheduler waits for the answer.
                self.let_go(Release::TakenBack);
                ("queued", None)
            }
            WaitState::Waking => ("waking", None),
            WaitState::AgentConnected => ("connected", None),
            WaitState::Loading => ("loading", None),
            WaitState::Go {
                node,
                base_url,
                loaded,
                ..
            } => {
                self.send(&node, &base_url);
                (if loaded { "processing" } else { "loading" }, Some(node))
            }
        };
        let changed = self.state != word || self.state_node != node;
        self.state = word;
        self.state_node = node;
        changed
    }

    /// Drops the connection to the node, if there is one, then gives the call
    /// back.
    fn let_go(&mut self, why: Release) {
        self.stage = Stage::Queued;
        self.ticket.release(why);
    }

    fn send(&mut self, node: &NodeId, base_url: &str) {
        self.rename();
        let request = &self.request;
        let url = format!("{}{}", base_url.trim_end_matches('/'), request.target);
        let key = request.node_keys.authorization(node);
        let sending = request
            .http
            .post(url)
            .headers(for_node(&request.headers, key))
            .body(request.body.clone())
            .send();
        self.stage = Stage::Sent(node.clone(), Box::pin(sending));
    }

    /// The configuration may have been replaced while the call was waiting:
    /// the node is asked for the model under the name it has now.
    fn rename(&mut self) {
        let config = Arc::clone(&self.request.config.borrow());
        let request = &mut self.request;
        let same_name = config
            .resolve(&request.requested)
            .filter(|resolved| resolved.model.id == request.model);
        let send_as = same_name
            .or_else(|| config.resolve(request.model.as_str()))
            .map(|resolved| resolved.send_as);
        if let Some(send_as) = send_as.filter(|name| *name != request.sent_as)
            && let Ok(body) = replace_model(&request.body, send_as)
        {
            request.body = body;
            request.sent_as = send_as.to_owned();
        }
    }

    /// The engine has answered: is it an answer for the client? `None`: not
    /// yet, or the call is back in the queue.
    async fn head_received(&mut self, response: reqwest::Response) -> Option<Step> {
        let Stage::Sent(node, _) = &self.stage else {
            return None;
        };
        let node = node.clone();
        let status = response.status();
        // A llama-swap paused under the call says so with 500, 502 or 503,
        // depending on how far the call had got.
        if status.is_server_error() && self.ticket.node_paused().await {
            // What becomes of the call is in the next state.
            self.stage = Stage::Queued;
            return None;
        }
        // With nothing in it, it is llama-swap that speaks: the engine died
        // under the call, or before it, and that has not been noticed yet. When
        // an engine cannot start llama-swap says so, and that is the answer.
        if status == StatusCode::BAD_GATEWAY && response.content_length() == Some(0) {
            self.warn_cut("the engine behind llama-swap gave no answer");
            self.let_go(Release::NoAnswer);
            return None;
        }
        if is_about_the_key(status) {
            return self.key_refused(&node, status).await;
        }
        let model = &self.request.model;
        if status.is_success() && self.request.node_keys.note(&node, model, false) {
            tracing::info!(%node, %model, "the node accepts the key of the gateway again");
        }
        let waits =
            self.request.streaming && status.is_success() && is_event_stream(response.headers());
        self.stage = Stage::Headed(node, response, Vec::new());
        if waits {
            // The content is what counts, and it has not begun.
            return None;
        }
        self.claim().await
    }

    /// The client has shown its key to the gateway, and the node has seen the
    /// gateway's alone: what it refuses is that one. Passed on as it is, the
    /// client would believe its own to be wrong. `None` as above.
    async fn key_refused(&mut self, node: &NodeId, status: StatusCode) -> Option<Step> {
        if !self.ticket.deliver().await {
            self.let_go(Release::TakenBack);
            return None;
        }
        let model = &self.request.model;
        if self.request.node_keys.note(node, model, true) {
            tracing::error!(
                %node,
                %model,
                status = status.as_u16(),
                "the node refuses the key of the gateway. 401: llama-swap does not know it, or \
                 the engine wants one of its own. 403: it may not call this model"
            );
        }
        self.stage = Stage::Over;
        let outcome = Outcome::UpstreamError(status.as_u16());
        self.ticket.finish(outcome, self.tap.finish());
        Some(Step::Failed(Failure::KeyRefused))
    }

    /// Something has come after the headers: is it an answer? `None` as above.
    async fn content_received(&mut self, bytes: &[u8]) -> Option<Step> {
        let Stage::Headed(_, _, content) = &mut self.stage else {
            return None;
        };
        content.extend_from_slice(bytes);
        let loading = loading_pieces(content);
        let rest = &content[loading..];
        if rest.len() > MAX_HELD || has_whole_event(rest) {
            let mut start = UsageTap::new(self.request.flavor, true);
            start.feed(content);
            return self.judge(start.is_refused()).await;
        }
        if loading == 0 {
            return None;
        }
        // The engine has not seen the call yet: the client reads this, and the
        // call can still be taken back or sent again.
        let rest = content.split_off(loading);
        self.loading = std::mem::replace(content, rest).into();
        Some(Step::Loading)
    }

    /// The stream has ended before its first event did. That is no answer,
    /// unless what there is of it says how it ends, or is a refusal: that of a
    /// request that had to wait for its model comes as it is after what
    /// llama-swap said meanwhile, and there is no status to tell it by. `None`
    /// as above.
    async fn content_over(&mut self) -> Option<Step> {
        let Stage::Headed(node, _, content) = &self.stage else {
            return None;
        };
        if self.in_band
            && let Some(status) = request_refused(content)
        {
            if is_about_the_key(status) {
                let node = node.clone();
                return self.key_refused(&node, status).await;
            }
            let step = self.claim().await?;
            self.status = status;
            self.is_stream = false;
            return Some(step);
        }
        let mut all = UsageTap::new(self.request.flavor, true);
        all.feed(content);
        all.finish();
        if all.is_complete() {
            return self.judge(all.is_refused()).await;
        }
        self.warn_cut("a stream ended before its answer began");
        self.let_go(Release::NoAnswer);
        None
    }

    /// The answer has begun. An engine can send its headers before it knows
    /// whether it will answer: then its refusal is in the stream, and there is
    /// no status to tell it by. `None` as above.
    async fn judge(&mut self, refused: bool) -> Option<Step> {
        if refused && self.ticket.node_paused().await {
            self.stage = Stage::Queued;
            return None;
        }
        self.claim().await
    }

    /// The answer is about to be passed on: asks for the right to do it.
    /// `None`: the call has been taken back.
    async fn claim(&mut self) -> Option<Step> {
        if !self.ticket.deliver().await {
            self.let_go(Release::TakenBack);
            return None;
        }
        let stage = std::mem::replace(&mut self.stage, Stage::Over);
        let Stage::Headed(node, response, content) = stage else {
            return None;
        };
        let first = (!content.is_empty()).then(|| content.into());
        self.status = response.status();
        self.left = response.content_length();
        let event_stream = is_event_stream(response.headers());
        self.is_stream = self.status.is_success() && event_stream;
        // What the engine sends counts, not what the client has asked for.
        self.tap = UsageTap::new(self.request.flavor, event_stream);
        self.stage = Stage::Passing(response, first);
        Some(Step::Answer(node))
    }

    /// Starts a stream although the answer has not begun.
    fn commit(mut self) -> Response {
        self.in_band = true;
        let mut response = Response::default();
        let headers = response.headers_mut();
        headers.insert(
            header::CONTENT_TYPE,
            HeaderValue::from_static("text/event-stream"),
        );
        headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-cache"));
        // Which node will answer is not settled, even if one is at work.
        self.sign(headers, None);
        self.next_comment = Instant::now();
        *response.body_mut() = self.into_body();
        response
    }

    /// Passes the engine's answer on, with its status and headers.
    fn pass_on(mut self, node: &NodeId) -> Response {
        let mut response = Response::default();
        *response.status_mut() = self.status;
        if let Stage::Passing(upstream, _) = &self.stage {
            self.in_band = is_event_stream(upstream.headers());
            *response.headers_mut() = if self.in_band {
                for_client_stream(upstream.headers())
            } else {
                for_client(upstream.headers())
            };
        }
        self.sign(response.headers_mut(), Some(node));
        *response.body_mut() = self.into_body();
        response
    }

    /// Adds the gateway's own headers. `node` is the one that has answered.
    fn sign(&self, headers: &mut HeaderMap, node: Option<&NodeId>) {
        let node = node.map(NodeId::as_str);
        for (name, value) in [
            (X_CALL, Some(self.request.id.as_str())),
            (X_MODEL, Some(self.request.model.as_str())),
            (X_NODE, node),
        ] {
            // Identifiers are plain ASCII.
            if let Some(value) = value.and_then(|value| HeaderValue::from_str(value).ok()) {
                headers.insert(name, value);
            }
        }
    }

    fn into_body(self) -> Body {
        Body::from_stream(stream::unfold(self, |mut exchange| async move {
            let frame = exchange.next_frame().await?;
            Some((frame, exchange))
        }))
    }

    /// The next piece of the response body.
    async fn next_frame(&mut self) -> Option<io::Result<Bytes>> {
        loop {
            if !self.loading.is_empty() {
                return Some(Ok(std::mem::take(&mut self.loading)));
            }
            match self.stage {
                Stage::Over => return None,
                Stage::Passing(..) => return self.pass().await,
                _ => {}
            }
            match self.advance(Some(self.next_comment)).await {
                Step::Status | Step::Alarm => return Some(Ok(self.comment())),
                Step::Loading => {}
                Step::Answer(_) if self.is_stream => {}
                Step::Answer(_) => return Some(Ok(self.refusal().await)),
                Step::Failed(failure) => return Some(Ok(self.error(failure))),
            }
        }
    }

    fn comment(&mut self) -> Bytes {
        self.next_comment = Instant::now() + self.request.status_interval;
        let mut state = json!({"state": self.state});
        if let Some(node) = &self.state_node {
            state["node"] = Value::from(node.as_str());
        }
        Bytes::from(format!(": deceneo {state}\n\n"))
    }

    /// The next bytes of the answer, read on their way.
    async fn pass(&mut self) -> Option<io::Result<Bytes>> {
        match self.receive().await {
            Ok(Some(bytes)) => {
                self.tap.feed(&bytes);
                self.left = self
                    .left
                    .map(|left| left.saturating_sub(bytes.len() as u64));
                for byte in bytes.iter().rev().take(self.tail.len()).rev() {
                    self.tail.rotate_left(1);
                    self.tail[3] = *byte;
                }
                Some(Ok(bytes))
            }
            Ok(None) => {
                self.stage = Stage::Over;
                let usage = self.tap.finish();
                if !self.is_stream || self.tap.is_complete() {
                    if self.tap.is_refused() {
                        self.warn_cut("a stream ended with an error of its engine");
                    }
                    self.finish(self.outcome(), usage);
                    return None;
                }
                // It looks like the end, and the client would take it for one.
                self.warn_cut("a stream ended without its last event");
                self.ticket.finish(Outcome::AnswerCut, usage);
                Some(Ok(self.error(Failure::AnswerCut)))
            }
            Err(failure) => {
                self.stage = Stage::Over;
                self.ticket.finish(Outcome::NodeLost, self.tap.finish());
                Some(if self.in_band {
                    Ok(self.error(failure))
                } else {
                    // Too late for anything but breaking the connection.
                    Err(io::Error::other("the node was lost"))
                })
            }
        }
    }

    fn warn_cut(&self, what: &'static str) {
        let node = self.state_node.as_ref().map(NodeId::as_str);
        let (call, model) = (&self.request.id, &self.request.model);
        tracing::warn!(%call, node, %model, "{what}");
    }

    /// Bytes of an answer that is the client's; `None` at its end.
    async fn receive(&mut self) -> Result<Option<Bytes>, Failure> {
        let Stage::Passing(response, first) = &mut self.stage else {
            return Ok(None);
        };
        if let Some(first) = first.take() {
            return Ok(Some(first));
        }
        loop {
            let chunk = tokio::select! {
                biased;
                failure = lost(&mut self.ticket) => return Err(Failure::Wait(failure)),
                chunk = response.chunk() => chunk,
            };
            match chunk {
                Ok(Some(bytes)) if bytes.is_empty() => {}
                Ok(chunk) => return Ok(chunk),
                Err(error) => {
                    let error = error.without_url();
                    tracing::warn!(call = %self.request.id, %error, "the node broke off an answer");
                    return Err(Failure::Wait(WaitFailure::NodeLost));
                }
            }
        }
    }

    /// An error as the last event of the stream.
    fn error(&self, failure: Failure) -> Bytes {
        self.last_event(failure.code(), failure.message())
    }

    fn last_event(&self, code: &str, message: &str) -> Bytes {
        let event = error_event(self.request.flavor, code, message);
        if self.tail.ends_with(b"\n\n") || self.tail.ends_with(b"\r\n\r\n") {
            return event;
        }
        // The answer broke off inside an event: close it, or the error would
        // be read as part of it.
        [b"\n\n", event.as_ref()].concat().into()
    }

    /// The client has been told 200 and is reading a stream, but the engine
    /// has not sent one: it has refused the call, and its message goes into the
    /// stream, or it has answered in one piece, which nobody could read there.
    async fn refusal(&mut self) -> Bytes {
        let limit = self.request.refusal_timeout;
        // Late, whatever it was about to say: the client has waited enough.
        let body = timeout(limit, self.refusal_body())
            .await
            .unwrap_or_default();
        self.stage = Stage::Over;
        let outcome = Outcome::UpstreamError(self.status.as_u16());
        self.ticket.finish(outcome, self.tap.finish());
        let message = refusal_message(&body).unwrap_or_else(|| {
            let status = self.status.as_u16();
            format!("The engine answered with status {status} and no stream.")
        });
        self.last_event(code::ENGINE_ERROR, &message)
    }

    /// The body of a refusal, or as much of it as there is.
    async fn refusal_body(&mut self) -> Vec<u8> {
        let mut body = Vec::new();
        while !self.status.is_success() && body.len() < MAX_REFUSAL {
            match self.receive().await {
                Ok(Some(bytes)) => body.extend_from_slice(&bytes),
                // What has arrived will do.
                Ok(None) | Err(_) => break,
            }
        }
        body.truncate(MAX_REFUSAL);
        body
    }

    /// All that the engine had to say has been passed on, or the client has gone.
    fn finish(&mut self, outcome: Outcome, usage: Usage) {
        if outcome == Outcome::AnswerCut && self.tap.is_about_the_request() {
            self.ticket.finish_refused(usage);
        } else {
            self.ticket.finish(outcome, usage);
        }
    }

    /// How the call ends if all that the engine had to say has been passed on.
    fn outcome(&self) -> Outcome {
        if !self.status.is_success() {
            Outcome::UpstreamError(self.status.as_u16())
        } else if self.tap.is_refused() {
            Outcome::AnswerCut
        } else {
            Outcome::Ok
        }
    }
}

impl Drop for Exchange {
    /// Nobody is reading any more. A client that has everything may leave
    /// without waiting for the end of the stream, and the server does not ask
    /// for more than the length announced: that is an answer, not a client
    /// that has gone. After the end this does nothing.
    fn drop(&mut self) {
        let whole = matches!(self.stage, Stage::Passing(_, None))
            && (self.left == Some(0) || self.tap.is_complete());
        let outcome = if whole {
            self.outcome()
        } else {
            Outcome::ClientGone
        };
        // First the connection to the node, then the word that its place is
        // free.
        self.stage = Stage::Over;
        let usage = self.tap.finish();
        self.finish(outcome, usage);
    }
}

/// The node knows no key but the gateway's.
fn is_about_the_key(status: StatusCode) -> bool {
    matches!(status, StatusCode::UNAUTHORIZED | StatusCode::FORBIDDEN)
}

/// The stream has got to the end of an event: an empty line after one that is
/// not a comment.
fn has_whole_event(stream: &[u8]) -> bool {
    let mut begun = false;
    // What comes after the last line break is not a line yet.
    for line in stream.split_inclusive(|&byte| byte == b'\n') {
        let empty = line.trim_ascii().is_empty();
        if empty && begun && line.ends_with(b"\n") {
            return true;
        }
        begun |= !empty && !line.starts_with(b":");
    }
    false
}

async fn at(time: Option<Instant>) {
    match time {
        Some(time) => sleep_until(time).await,
        None => std::future::pending().await,
    }
}

/// Waits for the scheduler to say that a call whose answer has begun is lost.
/// If the scheduler stops, the answer can still be passed on to its end.
async fn lost(ticket: &mut Ticket) -> WaitFailure {
    loop {
        match ticket.next().await {
            Some(WaitState::Failed(failure)) => return failure,
            Some(_) => {}
            None => std::future::pending().await,
        }
    }
}
