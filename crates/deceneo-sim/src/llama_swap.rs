//! The fake llama-swap: an HTTP server that answers like the real one on the
//! paths the gateway and the agent use, with the timing and the failures the
//! tests need. What it replicates, and what it does not, is written down in
//! `docs/decisions/0002-llama-swap-api.md`.

mod events;
mod reply;
mod request;
mod state;

use std::collections::BTreeMap;
use std::convert::Infallible;
use std::io;
use std::net::Ipv4Addr;
use std::sync::Arc;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::combinators::UnsyncBoxBody;
use http_body_util::{BodyExt, Full, StreamBody};
use hyper::body::{Frame, Incoming};
use hyper::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, HeaderMap, HeaderValue};
use hyper::server::conn::http1;
use hyper::service::service_fn;
use hyper::{Method, Request, Response, StatusCode};
use hyper_util::rt::TokioIo;
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;
use tokio::task::{JoinHandle, JoinSet};

use crate::bound;
use reply::Api;
pub use reply::PROMPT_TOKENS;
use state::{Refusal, Shared, Stopped};

/// How the fake llama-swap is set up.
#[derive(Debug, Clone, Default)]
pub struct FakeOptions {
    /// The models it serves, by name. Names are whatever llama-swap is
    /// configured with (`gufo/qwen4-35b-a3b`), not Deceneo identifiers.
    pub models: Vec<String>,
    /// Other names for models: alias to model. A request for an alias runs the
    /// model, and finds it loaded if it is. Aliases of models that are not in
    /// `models` do not work.
    pub aliases: BTreeMap<String, String>,
    /// Requires `Authorization: Bearer <key>` on every path but `/health`.
    pub api_key: Option<String>,
    /// Time to load a model that is not loaded.
    pub load_time: Duration,
    /// Time to notice that the engine has died under its calls. Until then the
    /// model still counts as loaded, and the calls for it get an empty 502.
    pub notice_time: Duration,
    /// Time between two tokens of an answer.
    pub token_delay: Duration,
    /// Tokens in an answer.
    pub tokens: usize,
    /// The text of every token, on every path, streamed or not: an answer is
    /// this text `tokens` times over. `None` gives `tok0 `, `tok1 `, and so on.
    pub reply_text: Option<String>,
}

/// An inference request the fake received.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RecordedRequest {
    /// The path, without a query: `/v1/chat/completions`.
    pub path: String,
    /// The body, byte for byte as it arrived.
    pub body: Bytes,
    /// The `model` field as the client wrote it (a model or an alias); empty
    /// if the body has no readable one.
    pub model: String,
}

/// The fake llama-swap, listening on `127.0.0.1`. Dropping it, or calling
/// [`stop`](Self::stop), closes everything it opened.
pub struct FakeLlamaSwap {
    shared: Arc<Shared>,
    url: String,
    shutdown: Option<oneshot::Sender<()>>,
    task: JoinHandle<()>,
}

impl FakeLlamaSwap {
    /// Starts listening on an ephemeral port.
    ///
    /// # Panics
    ///
    /// If the loopback address cannot be bound: there is nothing to test on.
    pub async fn start(opts: FakeOptions) -> Self {
        let listener = bound(TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await);
        let addr = bound(listener.local_addr());
        let shared = Shared::new(opts);
        let (shutdown, stop) = oneshot::channel();
        let task = tokio::spawn(serve(listener, Arc::clone(&shared), stop));
        Self {
            shared,
            url: format!("http://{addr}"),
            shutdown: Some(shutdown),
            task,
        }
    }

    /// The base URL, like `http://127.0.0.1:41233`, without a trailing slash.
    pub fn url(&self) -> String {
        self.url.clone()
    }

    /// Every inference request received, in order of arrival, including the
    /// ones refused. Requests that failed authentication are not here.
    pub fn requests(&self) -> Vec<RecordedRequest> {
        self.shared.requests()
    }

    /// `false` makes the fake behave like a node that disappears, or a
    /// llama-swap that is not listening yet: connections are closed without a
    /// byte, the open ones and the calls in them included, and a stream breaks
    /// where it is. `true` serves again, with the loaded model and the
    /// pause as they were (a load that was in progress is gone).
    pub fn set_ready(&self, ready: bool) {
        self.shared.set_ready(ready);
    }

    /// The engine dies, as when it runs out of memory: the model is not loaded
    /// any more, and the calls on it end the way llama-swap ends them, a
    /// stream as if it were over. The next call starts the engine again, but
    /// not before [`notice_time`](FakeOptions::notice_time) has passed.
    pub fn kill_engine(&self) {
        self.shared.kill_engine();
    }

    /// `true` loses the `upsert` and `remove` messages of `/api/events` from
    /// now on: the open streams stay open and never learn of them, as happens
    /// with the real one to a reader that falls behind. The snapshot that a
    /// new stream begins with is still right.
    pub fn set_losing_events(&self, losing: bool) {
        self.shared.set_losing_events(losing);
    }

    /// Whether inference is paused (`POST /api/models/pause`).
    pub fn is_paused(&self) -> bool {
        self.shared.is_paused()
    }

    /// How many calls the client gave up on by closing the connection before
    /// the answer was over. Calls the node itself stopped are not counted.
    pub fn cancelled(&self) -> usize {
        self.shared.cancelled()
    }

    /// How many inference calls are in flight: arrived, not yet answered.
    pub fn in_flight(&self) -> usize {
        self.shared.in_flight()
    }

    /// Stops listening, closes every connection and returns when all is gone.
    pub async fn stop(mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            // The task may be gone already.
            let _ = shutdown.send(());
        }
        let _ = (&mut self.task).await;
    }
}

impl Drop for FakeLlamaSwap {
    fn drop(&mut self) {
        // Dropping the task drops the listener and the connections.
        self.task.abort();
    }
}

/// Accepts connections until told to stop, then closes them all.
async fn serve(listener: TcpListener, shared: Arc<Shared>, mut stop: oneshot::Receiver<()>) {
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            _ = &mut stop => break,
            accepted = listener.accept() => match accepted {
                Ok((stream, _)) if shared.is_ready() => {
                    connections.spawn(connection(stream, Arc::clone(&shared)));
                }
                // Not ready: accepted, then closed without a word.
                Ok(_) => {}
                // Out of descriptors, most likely: do not spin.
                Err(_) => tokio::time::sleep(Duration::from_millis(10)).await,
            },
            Some(_) = connections.join_next() => {}
        }
    }
    connections.shutdown().await;
}

/// Serves one connection until the client closes it, or until the fake is
/// not ready any more.
async fn connection(stream: TcpStream, shared: Arc<Shared>) {
    let service = {
        let shared = Arc::clone(&shared);
        service_fn(move |request| {
            let shared = Arc::clone(&shared);
            async move { Ok::<_, Infallible>(route(&shared, request).await) }
        })
    };
    let served = http1::Builder::new().serve_connection(TokioIo::new(stream), service);
    tokio::select! {
        // First: the calls that are cut must not get a word out.
        biased;
        () = shared.not_ready() => {}
        _ = served => {}
    }
}

type Body = UnsyncBoxBody<Bytes, io::Error>;

fn response(status: StatusCode, content_type: &'static str, body: Body) -> Response<Body> {
    let mut response = Response::new(body);
    *response.status_mut() = status;
    response
        .headers_mut()
        .insert(CONTENT_TYPE, HeaderValue::from_static(content_type));
    response
}

fn whole(status: StatusCode, content_type: &'static str, body: impl Into<Bytes>) -> Response<Body> {
    let body = Full::new(body.into())
        .map_err(|never: Infallible| match never {})
        .boxed_unsync();
    response(status, content_type, body)
}

fn text(status: StatusCode, text: &'static str) -> Response<Body> {
    whole(status, "text/plain; charset=utf-8", text)
}

/// An error of llama-swap itself, not of an engine.
fn error(status: StatusCode, kind: &str, code: &str, message: &str) -> Response<Body> {
    let error = format!(
        r#"{{"src":"llama-swap","error":{{"message":"{message}","type":"{kind}","param":null,"code":"{code}"}}}}"#
    );
    whole(status, "application/json", error)
}

fn not_found(message: &str) -> Response<Body> {
    let status = StatusCode::NOT_FOUND;
    error(status, "invalid_request_error", "not_found", message)
}

fn json(body: String) -> Response<Body> {
    whole(StatusCode::OK, "application/json", body)
}

fn event_stream<S>(frames: S) -> Response<Body>
where
    S: futures_util::Stream<Item = Result<Frame<Bytes>, io::Error>> + Send + 'static,
{
    let mut response = response(
        StatusCode::OK,
        "text/event-stream",
        StreamBody::new(frames).boxed_unsync(),
    );
    response
        .headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    response
}

fn authorized(shared: &Shared, headers: &HeaderMap) -> bool {
    let Some(key) = &shared.api_key else {
        return true;
    };
    headers
        .get(AUTHORIZATION)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.strip_prefix("Bearer "))
        .is_some_and(|token| token == key)
}

async fn route(shared: &Arc<Shared>, request: Request<Incoming>) -> Response<Body> {
    let (head, body) = request.into_parts();
    let path = head.uri.path();
    if path != "/health" && !authorized(shared, &head.headers) {
        return error(
            StatusCode::UNAUTHORIZED,
            "authentication_error",
            "unauthorized",
            "unauthorized: invalid or missing API key",
        );
    }
    match (&head.method, path) {
        (&Method::GET, "/health") => text(StatusCode::OK, "OK"),
        (&Method::GET, "/running") => json(shared.running()),
        (&Method::GET, "/v1/models") => json(shared.model_list()),
        (&Method::GET, "/api/events") => {
            let (initial, updates) = shared.open_events();
            let resync = Arc::clone(shared);
            event_stream(events::body(initial, updates, move || {
                resync.resync_events()
            }))
        }
        (&Method::POST, "/api/models/pause") => {
            shared.pause().await;
            json(r#"{"paused":true}"#.to_owned())
        }
        (&Method::POST, "/api/models/resume") => {
            shared.resume().await;
            json(r#"{"paused":false}"#.to_owned())
        }
        (&Method::POST, _) => match Api::from_path(path) {
            Some(api) => inference(shared, api, path, body).await,
            None => text(StatusCode::NOT_FOUND, "404 page not found\n"),
        },
        _ => text(StatusCode::NOT_FOUND, "404 page not found\n"),
    }
}

fn refused(why: Refusal) -> Response<Body> {
    match why {
        Refusal::NoModel => not_found("no model id could be identified"),
        Refusal::UnknownModel => not_found("no router for requested model"),
        Refusal::Paused => error(
            StatusCode::SERVICE_UNAVAILABLE,
            "server_error",
            "service_unavailable",
            "all inference is paused",
        ),
    }
}

/// What a call that has had no answer yet is told when it is stopped.
fn stopped(why: Stopped) -> Response<Body> {
    let message = match why {
        Stopped::Unloaded => "unspecific error: group: model unloaded",
        Stopped::EngineExited => "unspecific error: upstream command exited prematurely",
        // The second is told nothing: its connection is closed first.
        Stopped::Cut | Stopped::Vanished => {
            let mut response =
                Response::new(Full::default().map_err(io::Error::other).boxed_unsync());
            *response.status_mut() = StatusCode::BAD_GATEWAY;
            return response;
        }
    };
    let status = StatusCode::INTERNAL_SERVER_ERROR;
    error(status, "server_error", "internal_error", message)
}

/// An inference call: wait for the model, take the time the answer takes,
/// answer in one piece or as a stream.
async fn inference(shared: &Arc<Shared>, api: Api, path: &str, body: Incoming) -> Response<Body> {
    let Ok(body) = body.collect().await else {
        return text(StatusCode::BAD_REQUEST, "unreadable body");
    };
    let body = body.to_bytes();
    let fields = request::parse(&body);
    let streaming = api.generates() && fields.as_ref().is_some_and(|fields| fields.stream);

    let mut call = match shared.admit(path, &body, fields.as_ref()) {
        Ok(call) => call,
        Err(why) => return refused(why),
    };
    if let Err(why) = call.enter().await {
        call.release();
        return stopped(why);
    }
    call.started();
    let model = call.model().to_owned();

    if streaming {
        let chunks = reply::stream(api, &shared.answer(&model)).into_iter();
        let pace = shared.token_delay;
        let frames = futures_util::stream::unfold(Some((call, chunks)), move |state| async move {
            let (mut call, mut chunks) = state?;
            let Some(chunk) = chunks.next() else {
                call.release();
                return None;
            };
            if chunk.paced
                && !pace.is_zero()
                && let Err(why) = call.interruptible(tokio::time::sleep(pace)).await
            {
                // Over where it is: no closing events, no `[DONE]`. From
                // llama-swap that looks like the end of any other stream; from
                // a node that is gone it does not.
                call.release();
                return (why == Stopped::Vanished)
                    .then(|| (Err(io::Error::other("the node is gone")), None));
            }
            call.sent(chunk.bytes.len());
            // The call is over for the node when its last byte is handed over,
            // so that whoever sees the end of the answer sees it free.
            let last = chunks.as_slice().is_empty();
            if last {
                call.release();
            }
            let next = (!last).then_some((call, chunks));
            Some((Ok(Frame::data(chunk.bytes)), next))
        });
        return event_stream(frames);
    }

    let work = if api.generates() {
        shared.generation_time()
    } else {
        Duration::ZERO
    };
    if !work.is_zero()
        && let Err(why) = call.interruptible(tokio::time::sleep(work)).await
    {
        call.release();
        return stopped(why);
    }
    call.release();
    json(reply::body(api, &shared.answer(&model)))
}
