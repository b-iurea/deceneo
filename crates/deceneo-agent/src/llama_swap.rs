//! Follows what llama-swap is doing, and pauses and resumes it.
//!
//! One task, the watcher, holds everything known about llama-swap. It reports
//! every change as an [`Update`] and takes requests through a [`Handle`].
//!
//! # Rules
//!
//! - **The count of the requests in flight comes from `/api/events`.** Changes
//!   can get lost there without a sign, and a lost `remove` would leave a
//!   request that never ends: so the stream is opened again at every refresh,
//!   and at every [`Handle::check`], because it begins with a complete
//!   snapshot, which replaces all that was known.
//! - **No gap.** The old stream is read until the snapshot of the new one has
//!   arrived.
//! - **Unknown is not zero.** When `/api/events` cannot be read the update is
//!   [`Update::Silent`], never a state with nothing in flight. From the moment
//!   a stream ends until the next one begins its count is worth nothing: no
//!   pause relies on it.
//! - **Paused is not ready.** llama-swap remembers a pause across its own
//!   restarts and the ones of the machine, so when the agent starts it may be
//!   paused: it is resumed first, as many times as it takes, and until then it
//!   is reported as not ready. The same after a pause that is to be undone.
//! - `/running` says which models are loaded. It is read again at every
//!   `modelStatus` and at every refresh. If it cannot be read llama-swap is not
//!   ready, because nobody knows what it can serve, but the count still holds.
//!
//! The configuration of llama-swap is never touched, and the names of the
//! models are the ones it uses.

mod client;
mod events;

use std::collections::BTreeSet;
use std::pin::Pin;
use std::time::Duration;

use deceneo_proto::{InferenceState, LoadedModel};
use futures_util::FutureExt;
use tokio::sync::{mpsc, oneshot};
use tokio::time::{Instant, sleep_until};

use crate::net::Endpoint;
use crate::settings::Settings;
use crate::shutdown::{PauseIf, PauseOutcome};
use crate::task::AbortOnDrop;
use crate::tls;
use client::{Client, Error, Events};
use events::Message;

/// What changed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Update {
    Answering(InferenceState),
    /// The requests in flight are unknown.
    Silent {
        /// There was an answer, only not one that can be used: llama-swap may
        /// be working for others, and starting it again would cut them.
        answered: bool,
        why: String,
    },
}

enum Request {
    Check(oneshot::Sender<Option<u32>>),
    Pause(PauseIf, oneshot::Sender<PauseOutcome>),
    Resume(oneshot::Sender<()>),
}

/// The watcher, which lives as long as this.
pub struct LlamaSwap {
    pub handle: Handle,
    pub updates: mpsc::Receiver<Update>,
    pub(crate) _watcher: AbortOnDrop,
}

#[derive(Clone)]
pub struct Handle {
    requests: mpsc::Sender<Request>,
}

impl Handle {
    /// The requests in flight according to a snapshot taken after this call;
    /// `None` if there was none to be had.
    pub async fn check(&self) -> Option<u32> {
        let (reply, answer) = oneshot::channel();
        self.requests.send(Request::Check(reply)).await.ok()?;
        answer.await.ok()?
    }

    /// Pauses llama-swap, which cuts what is running, if `condition` holds at
    /// the last moment.
    pub async fn pause(&self, condition: PauseIf) -> PauseOutcome {
        let gone = || PauseOutcome::Failed("the watcher is gone".to_owned());
        let (reply, answer) = oneshot::channel();
        let request = Request::Pause(condition, reply);
        if self.requests.send(request).await.is_err() {
            return gone();
        }
        answer.await.unwrap_or_else(|_| gone())
    }

    /// Resumes llama-swap. Returns after the first attempt, whose result shows
    /// in the updates that came before; if it failed, others follow.
    pub async fn resume(&self) {
        let (reply, answer) = oneshot::channel();
        if self.requests.send(Request::Resume(reply)).await.is_ok() {
            let _ = answer.await;
        }
    }
}

/// Starts following the llama-swap of the settings.
pub fn follow(settings: &Settings) -> anyhow::Result<LlamaSwap> {
    let ms = Duration::from_millis;
    let timings = settings.timings;
    let tls = match &settings.llama_swap_ca {
        Some(ca) => Some(tls::to_llama_swap(ca)?),
        None => None,
    };
    let client = Client::new(
        Endpoint::new(settings.llama_swap()?, tls)?,
        settings.llama_swap_api_key_file.as_deref(),
        ms(timings.request_timeout_ms),
        ms(timings.pause_timeout_ms),
    )?;
    let (requests_in, requests) = mpsc::channel(8);
    let (updates_out, updates) = mpsc::channel(64);
    let now = Instant::now();
    let watcher = Watcher {
        client,
        refresh: ms(timings.snapshot_refresh_ms),
        retry: ms(timings.llama_swap_retry_ms),
        requests,
        updates: updates_out,
        published: None,
        stream: None,
        opened_at: now,
        next_open: now,
        opening: None,
        check: None,
        in_flight: BTreeSet::new(),
        models: None,
        reading: None,
        read_again: false,
        next_read: None,
        models_error: None,
        paused: true,
        next_resume: Some(now),
        refusal_told: false,
        control: None,
    };
    Ok(LlamaSwap {
        handle: Handle {
            requests: requests_in,
        },
        updates,
        _watcher: AbortOnDrop::spawn(watcher.run()),
    })
}

/// Something under way whose end the watcher waits for.
type Job<T> = Option<Pin<Box<dyn Future<Output = T> + Send>>>;

/// Waits for the job, for ever if there is none. Giving up the wait does not
/// lose the job.
async fn finished<T>(job: &mut Job<T>) -> T {
    match job {
        Some(work) => {
            let output = work.await;
            *job = None;
            output
        }
        None => std::future::pending().await,
    }
}

async fn next_message(stream: &mut Option<Events>) -> Result<Message, Error> {
    match stream {
        Some(events) => events.next().await,
        None => std::future::pending().await,
    }
}

/// A pause or a resume that has been answered.
enum Control {
    Paused(Result<(), Error>, oneshot::Sender<PauseOutcome>),
    /// Nobody waits for the attempts after the first.
    Resumed(Result<(), Error>, Option<oneshot::Sender<()>>),
}

struct Watcher {
    client: Client,
    refresh: Duration,
    retry: Duration,
    requests: mpsc::Receiver<Request>,
    updates: mpsc::Sender<Update>,
    /// The last update sent.
    published: Option<Update>,

    stream: Option<Events>,
    opened_at: Instant,
    /// When to open the stream again: to refresh the count, or because there
    /// is none.
    next_open: Instant,
    opening: Job<Result<(Events, BTreeSet<String>), Error>>,
    /// Who waits for the stream being opened.
    check: Option<oneshot::Sender<Option<u32>>>,
    /// The ids of the requests in flight, as long as there is a stream.
    in_flight: BTreeSet<String>,

    /// `None` if `/running` could not be read, or not yet.
    models: Option<Vec<LoadedModel>>,
    reading: Job<Result<Vec<LoadedModel>, Error>>,
    /// Something changed while `/running` was being read.
    read_again: bool,
    /// When to read it again after a failure.
    next_read: Option<Instant>,
    /// The last failure, which is said in the log once.
    models_error: Option<Error>,

    /// It is paused, or may be.
    paused: bool,
    /// When to try to resume it, if it is to be resumed.
    next_resume: Option<Instant>,
    /// It was said in the log that llama-swap refuses to be resumed.
    refusal_told: bool,
    /// One at a time, so that a resume never overtakes the pause it undoes.
    control: Job<Control>,
}

impl Watcher {
    async fn run(mut self) {
        loop {
            let resume_at = self.next_resume.unwrap_or(self.next_open);
            let read_at = self.next_read.unwrap_or(self.next_open);
            tokio::select! {
                message = next_message(&mut self.stream) => self.heard(message).await,
                opened = finished(&mut self.opening) => self.opened(opened).await,
                models = finished(&mut self.reading) => self.read(models).await,
                control = finished(&mut self.control) => self.controlled(control).await,
                request = self.requests.recv(), if self.control.is_none() => match request {
                    Some(request) => self.asked(request).await,
                    None => return,
                },
                () = sleep_until(self.next_open), if self.opening.is_none() => self.open(),
                () = sleep_until(read_at), if self.next_read.is_some() => self.read_models(),
                () = sleep_until(resume_at),
                    if self.next_resume.is_some() && self.control.is_none() => self.resume(None),
            }
        }
    }

    /// Opens a new stream; the old one goes on until the new one is there.
    fn open(&mut self) {
        let client = self.client.clone();
        self.opening = Some(Box::pin(async move { client.events().await }));
    }

    fn read_models(&mut self) {
        self.next_read = None;
        if self.reading.is_some() {
            self.read_again = true;
            return;
        }
        let client = self.client.clone();
        self.reading = Some(Box::pin(async move { client.running().await }));
    }

    fn resume(&mut self, reply: Option<oneshot::Sender<()>>) {
        let client = self.client.clone();
        self.next_resume = None;
        self.control = Some(Box::pin(async move {
            Control::Resumed(client.resume().await, reply)
        }));
    }

    async fn asked(&mut self, request: Request) {
        match request {
            Request::Check(reply) => {
                // One that was being opened already may have an older snapshot.
                self.open();
                self.check = Some(reply);
            }
            Request::Pause(condition, reply) => {
                // What has arrived so far, before deciding.
                while let Some(message) = next_message(&mut self.stream).now_or_never() {
                    self.heard(message).await;
                }
                let objection = match (condition, self.count()) {
                    (PauseIf::Always, _)
                    | (PauseIf::NotBusy, None | Some(0))
                    | (PauseIf::Idle, Some(0)) => None,
                    (PauseIf::NotBusy | PauseIf::Idle, Some(count)) => {
                        Some(PauseOutcome::Busy(count))
                    }
                    (PauseIf::Idle, None) => Some(PauseOutcome::Unknown),
                };
                if let Some(objection) = objection {
                    let _ = reply.send(objection);
                    return;
                }
                self.paused = true;
                self.next_resume = None;
                self.publish().await;
                let client = self.client.clone();
                self.control = Some(Box::pin(async move {
                    Control::Paused(client.pause().await, reply)
                }));
            }
            Request::Resume(reply) => self.resume(Some(reply)),
        }
    }

    async fn heard(&mut self, message: Result<Message, Error>) {
        match message {
            Ok(Message::Snapshot(ids)) => self.in_flight = ids,
            Ok(Message::Upsert(id)) => {
                self.in_flight.insert(id);
            }
            Ok(Message::Remove(id)) => {
                self.in_flight.remove(&id);
            }
            Ok(Message::ModelStatus) => self.read_models(),
            Err(error) => {
                // Opening it again says whether llama-swap is gone. Not at once
                // if it has only just been opened: it could end every time.
                tracing::debug!(%error, "the stream of events ended");
                self.stream = None;
                self.next_open = Instant::now().max(self.opened_at + self.retry);
            }
        }
        self.publish().await;
    }

    async fn opened(&mut self, opened: Result<(Events, BTreeSet<String>), Error>) {
        let check = self.check.take();
        let count = match opened {
            Ok((stream, ids)) => {
                self.stream = Some(stream);
                self.in_flight = ids;
                self.opened_at = Instant::now();
                self.next_open = self.opened_at + self.refresh;
                self.read_models();
                self.publish().await;
                self.count()
            }
            Err(error) => {
                self.silent(&error).await;
                None
            }
        };
        if let Some(check) = check {
            let _ = check.send(count);
        }
    }

    async fn read(&mut self, models: Result<Vec<LoadedModel>, Error>) {
        match models {
            Ok(models) => {
                self.models = Some(models);
                self.models_error = None;
            }
            // Whether llama-swap is gone is for the stream to say.
            Err(error) => {
                self.models = None;
                self.next_read = Some(Instant::now() + self.retry);
                if self.models_error.as_ref() != Some(&error) {
                    tracing::warn!(%error, "the models of llama-swap cannot be read: the node is not ready");
                    self.models_error = Some(error);
                }
            }
        }
        if std::mem::take(&mut self.read_again) {
            self.read_models();
        }
        self.publish().await;
    }

    async fn controlled(&mut self, control: Control) {
        match control {
            // Still paused, or perhaps paused: until it is resumed.
            Control::Paused(result, reply) => {
                let _ = reply.send(match result {
                    Ok(()) => PauseOutcome::Paused,
                    Err(error @ Error::Refused(_)) => PauseOutcome::Refused(error.to_string()),
                    Err(error) => PauseOutcome::Failed(error.to_string()),
                });
            }
            Control::Resumed(result, reply) => {
                match result {
                    Ok(()) => {
                        self.paused = false;
                        self.refusal_told = false;
                    }
                    Err(error) => {
                        // Silence is reported by itself. A refusal would keep
                        // the node out of work with no other sign.
                        if matches!(error, Error::Refused(_)) && !self.refusal_told {
                            self.refusal_told = true;
                            tracing::error!(
                                %error,
                                "llama-swap refuses to be resumed: the node stays not ready"
                            );
                        }
                        self.next_resume = Some(Instant::now() + self.retry);
                    }
                }
                // Before the reply: whoever waits for it finds the new state.
                self.publish().await;
                if let Some(reply) = reply {
                    let _ = reply.send(());
                }
            }
        }
    }

    /// The requests in flight, if they are known.
    fn count(&self) -> Option<u32> {
        let count = u32::try_from(self.in_flight.len()).unwrap_or(u32::MAX);
        self.stream.is_some().then_some(count)
    }

    /// Nothing that was known holds any more.
    async fn silent(&mut self, error: &Error) {
        self.stream = None;
        self.in_flight.clear();
        self.models = None;
        self.reading = None;
        self.read_again = false;
        self.next_read = None;
        self.next_open = Instant::now() + self.retry;
        self.send(Update::Silent {
            answered: error.is_answer(),
            why: error.to_string(),
        })
        .await;
    }

    /// Says what is known, if it has changed. Between two streams nothing is
    /// said: the next one begins, or cannot be opened, in a moment.
    async fn publish(&mut self) {
        let Some(in_flight) = self.count() else {
            return;
        };
        let state = InferenceState {
            ready: self.models.is_some() && !self.paused,
            models: self.models.clone().unwrap_or_default(),
            in_flight,
        };
        self.send(Update::Answering(state)).await;
    }

    async fn send(&mut self, update: Update) {
        if self.published.as_ref() != Some(&update) {
            // The agent is gone: the next request says so.
            let _ = self.updates.send(update.clone()).await;
            self.published = Some(update);
        }
    }
}
