//! What the fake llama-swap remembers and how calls move through it: the
//! model that is loaded, the calls in flight, the pause, the record of requests.

use std::collections::BTreeMap;
use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use bytes::Bytes;
use serde_json::json;
use tokio::sync::{broadcast, watch};
use tokio::time::Instant;

use super::events::{self, InFlightRequest};
use super::reply::Answer;
use super::request::Fields;
use super::{FakeOptions, RecordedRequest};

/// How often, at most, a call in flight is announced again while bytes flow.
const UPSERT_EVERY: Duration = Duration::from_millis(250);

/// Messages a reader of `/api/events` can fall behind by before some are dropped
/// (the real one buffers 1024 as well).
const EVENT_BACKLOG: usize = 1024;

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    // The state is plain data that every update leaves consistent, so a panic
    // in another task is no reason to refuse to read it.
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

/// The one place a model can be loaded.
#[derive(Debug, Clone, Default)]
struct Slot {
    /// The model that is loaded, or being loaded.
    loaded: Option<String>,
    /// It is being loaded: not ready yet.
    starting: bool,
    /// Its engine is dead, and nobody has noticed yet: which death it was.
    dead: Option<u64>,
    /// Calls running on it.
    active: usize,
}

/// A call in flight, as the tracker knows it.
struct Tracked {
    model: String,
    path: String,
    started: Instant,
    last_upsert: Instant,
    resp_bytes: u64,
}

impl Tracked {
    fn describe(&self, id: u64) -> InFlightRequest {
        InFlightRequest {
            id: id.to_string(),
            model: self.model.clone(),
            req_path: self.path.clone(),
            method: "POST",
            resp_bytes: self.resp_bytes,
            elapsed_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
        }
    }
}

#[derive(Default)]
struct State {
    paused: bool,
    requests: Vec<RecordedRequest>,
    calls: BTreeMap<u64, Tracked>,
    next_id: u64,
}

/// Why a request does not get to run.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Refusal {
    /// Its body names no model.
    NoModel,
    /// It names one that is not there.
    UnknownModel,
    /// Inference is paused.
    Paused,
}

/// Why the node stopped a call that it had let in.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Stopped {
    /// The pause, or the death of the engine, while the call waited for its
    /// model.
    Unloaded,
    EngineExited,
    /// Either, while the engine was at work on it. Or the engine was dead
    /// already, and nobody had noticed.
    Cut,
    /// The simulator is not ready: nobody can be told anything.
    Vanished,
}

/// How many times each thing that stops calls has happened. A call compares
/// these with what they were when it arrived.
#[derive(Debug, Clone, Copy, Default)]
struct Interruptions {
    vanished: u64,
    pauses: u64,
    /// Only the calls that are on the engine mind.
    engine_deaths: u64,
}

/// Everything the connections share.
pub(super) struct Shared {
    /// Names of the models, sorted.
    pub(super) models: Vec<String>,
    aliases: BTreeMap<String, String>,
    pub(super) api_key: Option<String>,
    load_time: Duration,
    notice_time: Duration,
    pub(super) token_delay: Duration,
    tokens: usize,
    reply_text: Option<String>,

    state: Mutex<State>,
    slot: watch::Sender<Slot>,
    /// Calls wait here, in order of arrival, to find their model loaded.
    gate: tokio::sync::Mutex<()>,
    /// Pause and resume run one at a time.
    control: tokio::sync::Mutex<()>,
    interruptions: watch::Sender<Interruptions>,
    /// The number of calls in flight, for whoever waits for it to be zero.
    in_flight: watch::Sender<usize>,
    /// Messages for `/api/events`, already framed.
    events: broadcast::Sender<Bytes>,
    /// The `inflight` updates go nowhere.
    losing_events: AtomicBool,
    ready: watch::Sender<bool>,
    cancelled: AtomicUsize,
}

impl Shared {
    pub(super) fn new(opts: FakeOptions) -> Arc<Self> {
        let mut models = opts.models;
        models.sort();
        models.dedup();
        Arc::new(Self {
            models,
            aliases: opts.aliases,
            api_key: opts.api_key,
            load_time: opts.load_time,
            notice_time: opts.notice_time,
            token_delay: opts.token_delay,
            tokens: opts.tokens,
            reply_text: opts.reply_text,
            state: Mutex::default(),
            slot: watch::channel(Slot::default()).0,
            gate: tokio::sync::Mutex::new(()),
            control: tokio::sync::Mutex::new(()),
            interruptions: watch::channel(Interruptions::default()).0,
            in_flight: watch::channel(0).0,
            events: broadcast::channel(EVENT_BACKLOG).0,
            losing_events: AtomicBool::new(false),
            ready: watch::channel(true).0,
            cancelled: AtomicUsize::new(0),
        })
    }

    /// The model that `name` stands for: itself if it is a model, else the
    /// model of the alias of that name, if it exists.
    fn resolve(&self, name: &str) -> Option<&str> {
        let model = |candidate: &str| {
            self.models
                .iter()
                .map(String::as_str)
                .find(|model| *model == candidate)
        };
        model(name).or_else(|| model(self.aliases.get(name)?))
    }

    /// What `model` answers.
    pub(super) fn answer<'a>(&'a self, model: &'a str) -> Answer<'a> {
        Answer {
            model,
            tokens: self.tokens,
            text: self.reply_text.as_deref(),
        }
    }

    /// Time a call spends generating all its tokens.
    pub(super) fn generation_time(&self) -> Duration {
        let tokens = u32::try_from(self.tokens).unwrap_or(u32::MAX);
        self.token_delay.saturating_mul(tokens)
    }

    pub(super) fn is_ready(&self) -> bool {
        *self.ready.borrow()
    }

    /// Becoming not ready cuts the calls in progress: the caller closes the
    /// connections next, and the calls must know it was not the client.
    pub(super) fn set_ready(&self, ready: bool) {
        let _state = lock(&self.state);
        if !ready {
            self.interruptions.send_modify(|count| count.vanished += 1);
        }
        self.ready.send_replace(ready);
    }

    /// The engine is gone, and its model with it, as soon as that is noticed.
    /// The next call for it starts it again.
    pub(super) fn kill_engine(self: &Arc<Self>) {
        let mut unnoticed = None;
        // In the slot's lock: a call either was on the engine or finds none.
        self.update_slot(|slot| {
            self.interruptions
                .send_modify(|count| count.engine_deaths += 1);
            // One that is starting is being watched.
            if self.notice_time.is_zero() || slot.starting || slot.loaded.is_none() {
                slot.loaded = None;
                slot.starting = false;
            } else {
                slot.dead = Some(self.interruptions.borrow().engine_deaths);
                unnoticed = slot.dead;
            }
        });
        if unnoticed.is_some() {
            let shared = Arc::clone(self);
            tokio::spawn(async move {
                tokio::time::sleep(shared.notice_time).await;
                shared.update_slot(|slot| {
                    // Unless another model has taken its place.
                    if slot.dead == unnoticed {
                        slot.loaded = None;
                        slot.dead = None;
                    }
                });
            });
        }
    }

    /// Resolves when the simulator is not ready.
    pub(super) async fn not_ready(&self) {
        let mut ready = self.ready.subscribe();
        // The sender lives as long as `self`: an error cannot happen.
        let _ = ready.wait_for(|ready| !*ready).await;
    }

    pub(super) fn requests(&self) -> Vec<RecordedRequest> {
        lock(&self.state).requests.clone()
    }

    pub(super) fn is_paused(&self) -> bool {
        lock(&self.state).paused
    }

    pub(super) fn cancelled(&self) -> usize {
        self.cancelled.load(Ordering::SeqCst)
    }

    pub(super) fn in_flight(&self) -> usize {
        lock(&self.state).calls.len()
    }

    /// `/running`.
    pub(super) fn running(&self) -> String {
        let slot = self.slot.borrow();
        let state = if slot.starting { "starting" } else { "ready" };
        let running: Vec<_> = slot
            .loaded
            .iter()
            .map(|model| json!({"model": model, "state": state}))
            .collect();
        json!({"running": running}).to_string()
    }

    /// `/v1/models`.
    pub(super) fn model_list(&self) -> String {
        let data: Vec<_> = self
            .models
            .iter()
            .map(|id| json!({"id": id, "object": "model", "created": 0, "owned_by": "llama-swap"}))
            .collect();
        json!({"object": "list", "data": data}).to_string()
    }

    pub(super) fn set_losing_events(&self, losing: bool) {
        self.losing_events.store(losing, Ordering::SeqCst);
    }

    /// An update about a call, which a reader may be made to miss.
    fn publish_call(&self, message: Bytes) {
        if !self.losing_events.load(Ordering::SeqCst) {
            self.publish(message);
        }
    }

    fn publish(&self, message: Bytes) {
        // Nobody listening is not an error.
        let _ = self.events.send(message);
    }

    /// Changes the slot and announces a change of model status.
    fn update_slot(&self, change: impl FnOnce(&mut Slot)) {
        self.slot.send_modify(|slot| {
            let before = (slot.loaded.clone(), slot.starting);
            change(slot);
            if before != (slot.loaded.clone(), slot.starting) {
                self.publish(events::model_status(
                    &self.models,
                    slot.loaded.as_deref(),
                    slot.starting,
                ));
            }
        });
    }

    /// The calls in flight, as an `inflight` snapshot.
    fn snapshot(state: &State) -> Bytes {
        events::snapshot(
            state
                .calls
                .iter()
                .map(|(id, tracked)| tracked.describe(*id))
                .collect(),
        )
    }

    /// What opening `/api/events` sends, and the way to hear what comes next.
    /// Both come from the same instant: nothing is missed or sent twice.
    pub(super) fn open_events(&self) -> (Vec<Bytes>, broadcast::Receiver<Bytes>) {
        let state = lock(&self.state);
        let updates = self.events.subscribe();
        let slot = self.slot.borrow().clone();
        let initial = vec![
            events::model_status(&self.models, slot.loaded.as_deref(), slot.starting),
            events::ui_config(),
            events::profile_changed(),
            events::pause_changed(state.paused),
            Self::snapshot(&state),
        ];
        (initial, updates)
    }

    /// For a reader that missed messages: a fresh snapshot of the calls in
    /// flight and a new subscription from that same instant, so that the
    /// reader neither misses nor replays anything after it.
    pub(super) fn resync_events(&self) -> (Bytes, broadcast::Receiver<Bytes>) {
        let state = lock(&self.state);
        (Self::snapshot(&state), self.events.subscribe())
    }

    /// Records an inference request and, if it may run, starts tracking it.
    pub(super) fn admit(
        self: &Arc<Self>,
        path: &str,
        body: &Bytes,
        fields: Option<&Fields>,
    ) -> Result<Call, Refusal> {
        let mut state = lock(&self.state);
        state.requests.push(RecordedRequest {
            path: path.to_owned(),
            body: body.clone(),
            model: fields.map(|f| f.model.clone()).unwrap_or_default(),
        });
        // The model is looked for before the pause is.
        let fields = fields.ok_or(Refusal::NoModel)?;
        let model = self.resolve(&fields.model).ok_or(Refusal::UnknownModel)?;
        if state.paused {
            return Err(Refusal::Paused);
        }

        state.next_id += 1;
        let id = state.next_id;
        let now = Instant::now();
        state.calls.insert(
            id,
            Tracked {
                model: model.to_owned(),
                path: path.to_owned(),
                started: now,
                last_upsert: now,
                resp_bytes: 0,
            },
        );
        self.announce(&mut state, id);
        self.in_flight.send_replace(state.calls.len());

        let interruptions = self.interruptions.subscribe();
        let before = *interruptions.borrow();
        Ok(Call {
            shared: Arc::clone(self),
            id,
            model: model.to_owned(),
            interruptions,
            before,
            place: Place::Waiting,
            holds_slot: false,
            finished: false,
        })
    }

    /// Tells `/api/events` readers about call `id` as it is now.
    fn announce(&self, state: &mut State, id: u64) {
        if let Some(tracked) = state.calls.get_mut(&id) {
            tracked.last_upsert = Instant::now();
            self.publish_call(events::upsert(tracked.describe(id)));
        }
    }

    /// A call is over, whichever way: it stops being tracked, leaves its
    /// model, and if that was the last call of a pause, the model is unloaded.
    fn finish_call(&self, id: u64, holds_slot: bool) {
        let mut state = lock(&self.state);
        if state.calls.remove(&id).is_some() {
            self.publish_call(events::remove(id));
        }
        let unload = state.paused && state.calls.is_empty();
        if holds_slot || unload {
            self.update_slot(|slot| {
                if holds_slot {
                    slot.active = slot.active.saturating_sub(1);
                }
                if unload {
                    *slot = Slot::default();
                }
            });
        }
        self.in_flight.send_replace(state.calls.len());
    }

    /// `POST /api/models/pause`: refuses inference from now on, interrupts
    /// what is running and returns when nothing is left. The model is
    /// unloaded by the last call to go.
    pub(super) async fn pause(&self) {
        let _one_at_a_time = self.control.lock().await;
        let mut idle = self.in_flight.subscribe();
        {
            let mut state = lock(&self.state);
            state.paused = true;
            self.publish(events::pause_changed(true));
            self.interruptions.send_modify(|count| count.pauses += 1);
            if state.calls.is_empty() {
                self.update_slot(|slot| *slot = Slot::default());
            }
        }
        // The sender lives as long as `self`: an error cannot happen.
        let _ = idle.wait_for(|count| *count == 0).await;
    }

    /// `POST /api/models/resume`.
    pub(super) async fn resume(&self) {
        let _one_at_a_time = self.control.lock().await;
        let mut state = lock(&self.state);
        state.paused = false;
        self.publish(events::pause_changed(false));
    }
}

/// How far a call has got.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    /// It waits for its turn.
    Waiting,
    /// The engine is being started for it.
    Starting,
    /// The engine is at work on it.
    Running,
}

/// A call in flight, from the moment it arrives to the moment its last byte
/// is handed over. Dropping it before that is the client giving up, unless
/// the node stopped the call: see the `Drop` impl.
pub(super) struct Call {
    shared: Arc<Shared>,
    id: u64,
    model: String,
    interruptions: watch::Receiver<Interruptions>,
    /// What they were when the call arrived or, for the engine's deaths, when
    /// it got to the engine.
    before: Interruptions,
    place: Place,
    holds_slot: bool,
    finished: bool,
}

impl Call {
    /// The model that will serve the call (never an alias).
    pub(super) fn model(&self) -> &str {
        &self.model
    }

    /// What has stopped the call, if anything has.
    fn stopped_by(&self, now: &Interruptions) -> Option<Stopped> {
        let paused = now.pauses != self.before.pauses;
        let engine_died =
            self.place != Place::Waiting && now.engine_deaths != self.before.engine_deaths;
        if now.vanished != self.before.vanished {
            Some(Stopped::Vanished)
        } else if !paused && !engine_died {
            None
        } else if self.place == Place::Running {
            Some(Stopped::Cut)
        } else if paused {
            Some(Stopped::Unloaded)
        } else {
            Some(Stopped::EngineExited)
        }
    }

    /// Runs `work` unless the node stops the call first.
    pub(super) async fn interruptible<F: Future>(&mut self, work: F) -> Result<F::Output, Stopped> {
        let mut interruptions = self.interruptions.clone();
        let stopped = async {
            loop {
                if let Some(why) = self.stopped_by(&interruptions.borrow_and_update()) {
                    return why;
                }
                // The sender lives as long as `shared`: an error cannot happen.
                let _ = interruptions.changed().await;
            }
        };
        tokio::select! {
            biased;
            why = stopped => Err(why),
            output = work => Ok(output),
        }
    }

    /// The call is on the engine from here on. To be said in the slot's lock.
    fn reaches(&mut self, place: Place) {
        self.place = place;
        self.before.engine_deaths = self.interruptions.borrow().engine_deaths;
    }

    /// Waits for the call's turn and for its model to be loaded, unloading
    /// another one and loading this one if need be.
    ///
    /// Calls are served in order of arrival. A call for the model that is
    /// loaded joins the ones running; any other waits for them to finish.
    pub(super) async fn enter(&mut self) -> Result<(), Stopped> {
        let shared = Arc::clone(&self.shared);
        let _turn = self.interruptible(shared.gate.lock()).await?;

        let model = self.model.clone();
        let mut joined = false;
        let mut dead = false;
        shared.update_slot(|slot| {
            if slot.loaded.as_deref() != Some(model.as_str()) || slot.starting {
                return;
            }
            dead = slot.dead.is_some();
            if !dead {
                slot.active += 1;
                joined = true;
                self.reaches(Place::Running);
            }
        });
        if dead {
            return Err(Stopped::Cut);
        }
        if joined {
            self.holds_slot = true;
            return Ok(());
        }

        // Holding the turn, nothing else can start: wait for what runs to end.
        let mut slot = shared.slot.subscribe();
        self.interruptible(async {
            // The sender lives as long as `shared`: an error cannot happen.
            let _ = slot.wait_for(|slot| slot.active == 0).await;
        })
        .await?;

        shared.update_slot(|slot| {
            slot.loaded = Some(model.clone());
            slot.starting = true;
            slot.dead = None;
            self.reaches(Place::Starting);
        });
        let mut loading = Loading {
            shared: &shared,
            done: false,
        };
        if !shared.load_time.is_zero() {
            self.interruptible(tokio::time::sleep(shared.load_time))
                .await?;
        }
        let mut started = false;
        shared.update_slot(|slot| {
            // Unless the engine has died in this very instant.
            started = slot.starting;
            if started {
                slot.starting = false;
                slot.active += 1;
                self.reaches(Place::Running);
            }
        });
        if !started {
            return Err(Stopped::EngineExited);
        }
        loading.done = true;
        self.holds_slot = true;
        Ok(())
    }

    /// The call got its model: announce it again.
    pub(super) fn started(&self) {
        let mut state = lock(&self.shared.state);
        self.shared.announce(&mut state, self.id);
    }

    /// `bytes` of the answer went out.
    pub(super) fn sent(&self, bytes: usize) {
        let mut state = lock(&self.shared.state);
        let Some(tracked) = state.calls.get_mut(&self.id) else {
            return;
        };
        tracked.resp_bytes = tracked
            .resp_bytes
            .saturating_add(u64::try_from(bytes).unwrap_or(u64::MAX));
        if tracked.last_upsert.elapsed() >= UPSERT_EVERY {
            self.shared.announce(&mut state, self.id);
        }
    }

    /// The call is over (answered, or stopped by the node): free everything it
    /// holds. Not counted as cancelled.
    pub(super) fn release(&mut self) {
        if !self.finished {
            self.finished = true;
            self.shared.finish_call(self.id, self.holds_slot);
        }
    }
}

impl Drop for Call {
    /// Dropped before the answer was over: the connection was closed. If the
    /// node did not stop the call, it was the client, and it is counted.
    fn drop(&mut self) {
        if self.finished {
            return;
        }
        if self.stopped_by(&self.interruptions.borrow()).is_none() {
            self.shared.cancelled.fetch_add(1, Ordering::SeqCst);
        }
        self.release();
    }
}

/// A model being loaded. If the load does not finish, nothing is loaded.
struct Loading<'a> {
    shared: &'a Shared,
    done: bool,
}

impl Drop for Loading<'_> {
    fn drop(&mut self) {
        if !self.done {
            self.shared.update_slot(|slot| *slot = Slot::default());
        }
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests {
    use serde_json::Value;
    use tokio::sync::broadcast::error::TryRecvError;

    use super::*;

    /// The ids of the calls an `inflight` snapshot message lists.
    fn listed(snapshot: &Bytes) -> Vec<String> {
        let text = std::str::from_utf8(snapshot).unwrap();
        let envelope = text
            .strip_prefix("event:message\ndata:")
            .and_then(|rest| rest.strip_suffix("\n\n"))
            .unwrap();
        let envelope: Value = serde_json::from_str(envelope).unwrap();
        let inflight: Value = serde_json::from_str(envelope["data"].as_str().unwrap()).unwrap();
        assert_eq!(inflight["operation"], "snapshot");
        inflight["requests"]
            .as_array()
            .map(|requests| {
                requests
                    .iter()
                    .map(|request| request["id"].as_str().unwrap().to_string())
                    .collect()
            })
            .unwrap_or_default()
    }

    #[tokio::test]
    async fn resync_reads_the_calls_again_and_subscribes_from_that_instant() {
        let shared = Shared::new(FakeOptions {
            models: vec!["m".to_string()],
            ..FakeOptions::default()
        });
        let fields = Fields {
            model: "m".to_string(),
            stream: false,
        };
        let body = Bytes::from_static(b"{}");
        let admit = || {
            shared
                .admit("/v1/chat/completions", &body, Some(&fields))
                .ok()
                .unwrap()
        };
        let mut first = admit();
        let mut second = admit();
        first.release();

        // The snapshot is the state now: only the second call is in flight.
        let (snapshot, mut updates) = shared.resync_events();
        assert_eq!(listed(&snapshot), ["2"]);
        // What happened before it (the arrivals, the first call leaving) is
        // not replayed; what happens after it is heard, once.
        assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
        second.release();
        assert_eq!(updates.recv().await.unwrap(), events::remove(2));
        assert!(matches!(updates.try_recv(), Err(TryRecvError::Empty)));
    }
}
