#![allow(clippy::unwrap_used, reason = "tests")]

//! What happens in instants too short to be hit from outside: here the test
//! is the scheduler.

use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};

use axum::body::to_bytes;
use tokio::net::TcpListener;
use tokio::sync::{mpsc, oneshot};

use super::*;
use crate::proxy::node_client;
use crate::routing::CallId;
use crate::scheduler::TicketMessage;

/// The scheduler can take a call back in the instant between the first
/// byte and the question whether it may be delivered. Too short to be hit
/// from outside: here the test is the scheduler, and says no.
#[tokio::test]
async fn refused_delivery_shows_nothing_of_the_answer() {
    for (streaming, content_type) in [(true, "text/event-stream"), (false, "text/plain")] {
        let attempt = refuse_once(streaming, content_type);
        let body = timeout(Duration::from_secs(2), attempt).await.unwrap();
        assert_eq!(body, "data: answer 1\n\ndata: [DONE]\n\n");
    }
}

/// The body the client gets when its first answer may not be delivered.
async fn refuse_once(streaming: bool, content_type: &'static str) -> Bytes {
    // Each request gets another answer.
    let count = Arc::new(AtomicUsize::new(0));
    let app = axum::Router::new().fallback(move || {
        let number = count.fetch_add(1, Ordering::Relaxed);
        let headers = [(header::CONTENT_TYPE, content_type)];
        async move {
            (
                headers,
                format!("data: answer {number}\n\ndata: [DONE]\n\n"),
            )
        }
    });
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base_url = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, app).await.unwrap() });

    let (exchange, state, mut messages) = exchange(streaming);
    let response = tokio::spawn(exchange.respond());

    let go = |attempt| WaitState::Go {
        attempt,
        node: NodeId::new("node-a").unwrap(),
        base_url: base_url.clone(),
        loaded: true,
    };
    state.send_replace(go(1));
    asked(&mut messages).await.send(false).unwrap();
    // It says that it has let go, and only then may it be sent again.
    assert_eq!(released(&mut messages).await, (1, Release::TakenBack));
    state.send_replace(go(2));
    asked(&mut messages).await.send(true).unwrap();

    let body = response.await.unwrap().into_body();
    let body = to_bytes(body, usize::MAX).await.unwrap();
    server.abort();
    body
}

/// The scheduler sends the call and takes it back before the proxy looks:
/// `Go` is never seen, and the scheduler must have its answer all the same.
#[tokio::test]
async fn attempt_taken_back_unseen_is_released() {
    let (exchange, state, mut messages) = exchange(false);
    state.send_replace(WaitState::Go {
        attempt: 1,
        node: NodeId::new("node-a").unwrap(),
        // Nobody may try to connect.
        base_url: "http://127.0.0.1:1".to_owned(),
        loaded: true,
    });
    state.send_replace(WaitState::TakenBack { attempt: 1 });
    let response = tokio::spawn(exchange.respond());
    let released = timeout(Duration::from_secs(2), released(&mut messages)).await;
    assert_eq!(released.unwrap(), (1, Release::TakenBack));
    response.abort();
}

/// When the client leaves, the scheduler gives the place to another call as
/// soon as it hears of it: the node must have been left by then.
#[test]
fn node_is_left_before_the_scheduler_hears_of_it() {
    type Messages = Arc<Mutex<mpsc::UnboundedReceiver<(CallId, TicketMessage)>>>;
    /// When it closes it looks at what the scheduler has been told.
    struct Connection(Messages, Arc<AtomicBool>);
    impl Drop for Connection {
        fn drop(&mut self) {
            let told = self.0.lock().unwrap().try_recv().is_ok();
            self.1.store(told, Ordering::Relaxed);
        }
    }
    let (mut exchange, _state, messages) = exchange(false);
    let messages = Arc::new(Mutex::new(messages));
    let told_before = Arc::new(AtomicBool::new(true));
    let connection = Connection(Arc::clone(&messages), Arc::clone(&told_before));
    let sending = async move {
        let _connection = connection;
        std::future::pending().await
    };
    exchange.stage = Stage::Sent(NodeId::new("node-a").unwrap(), Box::pin(sending));
    drop(exchange);
    assert!(!told_before.load(Ordering::Relaxed));
    let (_, message) = messages.lock().unwrap().try_recv().unwrap();
    assert!(
        matches!(message, TicketMessage::Finished(Outcome::ClientGone, _)),
        "{message:?}"
    );
}

/// An exchange with its ticket, and the scheduler's end of the ticket.
fn exchange(
    streaming: bool,
) -> (
    Exchange,
    watch::Sender<WaitState>,
    mpsc::UnboundedReceiver<(CallId, TicketMessage)>,
) {
    let (state, events) = watch::channel(WaitState::Queued);
    let (messages_tx, messages) = mpsc::unbounded_channel();
    let ticket = Ticket::new(CallId(1), events, messages_tx);
    let request = Request {
        id: "call".to_owned(),
        flavor: ApiFlavor::OpenAi,
        streaming,
        target: "/v1/chat/completions".to_owned(),
        headers: HeaderMap::new(),
        requested: "m".to_owned(),
        model: ModelId::new("m").unwrap(),
        body: Bytes::from_static(b"{}"),
        sent_as: "m".to_owned(),
        _held: Box::new(()),
        http: node_client(deceneo_sim::trusting(&[])).unwrap(),
        node_keys: NodeKeys::default(),
        config: watch::channel(Arc::new(empty_config())).1,
        commit_stream_after: Duration::from_secs(5),
        status_interval: Duration::from_secs(5),
        refusal_timeout: Duration::from_secs(5),
    };
    (Exchange::new(request, ticket), state, messages)
}

/// The proxy has let go of an attempt.
async fn released(
    messages: &mut mpsc::UnboundedReceiver<(CallId, TicketMessage)>,
) -> (u64, Release) {
    match messages.recv().await.unwrap() {
        (_, TicketMessage::Released(attempt, why)) => (attempt, why),
        (_, other) => panic!("{other:?}"),
    }
}

/// The proxy asks for the right to deliver.
async fn asked(
    messages: &mut mpsc::UnboundedReceiver<(CallId, TicketMessage)>,
) -> oneshot::Sender<bool> {
    match messages.recv().await.unwrap() {
        (_, TicketMessage::Deliver(_, reply)) => reply,
        (_, other) => panic!("{other:?}"),
    }
}

fn empty_config() -> GatewayConfig {
    serde_json::from_value(json!({
        "clients": [], "models": [], "aliases": {}, "nodes": [], "policy": {},
    }))
    .unwrap()
}
