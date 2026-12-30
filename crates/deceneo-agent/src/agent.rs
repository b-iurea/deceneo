//! The main loop: it brings what happens to the parts that decide, and does
//! what they decide.
//!
//! The decisions are elsewhere: when the node is idle in [`crate::idle`], how
//! it goes off in [`crate::shutdown`], which commands may run in
//! [`crate::commands`]. The loop never waits for anything but the next event:
//! what takes time runs as a job, whose end is an event like the others. So it
//! can hear a `keep_awake` while a pause is on its way, and a loop that stops
//! going round is a fault the watchdog can see.
//!
//! # Rules
//!
//! - **The connection is not needed.** Without a gateway the node goes off for
//!   inactivity all the same.
//! - **After `hello` the state is told again**: `shutting_down` first if the
//!   node is going off, so that the gateway never takes it for ready, then
//!   `inference`, then the updates of commands that were not written to the
//!   connection before. One may arrive twice, never less than once while the
//!   agent runs.
//! - **The last `keep_awake` counts**, longer or shorter than the one before:
//!   the gateway is the only one who sends them. One that has expired ends the
//!   one in force, which is how it is taken back. The gateway repeats it after
//!   every `hello`: the same one again is not a reason to give up a shutdown,
//!   which may have been ordered after it.
//! - **A `keep_awake` lasts a day at most**, from when it arrives. Its end is
//!   written in wall time, and the clock of the node may be wrong: behind, it
//!   would hold the node on for years; ahead, it makes one that is still good
//!   look expired, and that is accepted. With the gateway there it lasts no
//!   longer than it should, because the gateway says when it is over.
//! - **One command at a time**, in the order they came. While one runs the
//!   node does not count as idle.
//! - **llama-swap is restarted at most once** in a period without answers, and
//!   only if there is no answer at all. One that refuses, or that cannot be
//!   understood, may be working for others.
//! - **Asked to stop**, the agent gives up a shutdown that has not reached
//!   `power_off`, waits for the outcomes under way and closes the connection.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex, MutexGuard, PoisonError};
use std::time::Duration;

use anyhow::Context;
use deceneo_proto::{
    Action as CommandAction, AgentMessage, CommandStatus, CommandUpdate, GatewayMessage, Hello,
    InferenceState, NodeId, PROTOCOL_VERSION, Service, SignedCommand, Telemetry, UnixMs, Welcome,
};
use tokio::sync::mpsc;
use tokio::task::{JoinError, JoinSet};
use tokio::time::{Instant, MissedTickBehavior, interval, sleep_until};
use tokio_util::sync::CancellationToken;

use crate::clock::{Clocks, after, between};
use crate::commands::{Decision, Executor, Situation, refused};
use crate::diagnostics::Diagnostics;
use crate::idle::{IdleTracker, Verdict};
use crate::link::{Event, Link, Outbox};
use crate::llama_swap::{self, Handle, LlamaSwap, Update};
use crate::power::Power;
use crate::settings::{Settings, Timings};
use crate::shutdown::{Action, Input, PauseOutcome, Sequence, Trigger};
use crate::telemetry::{Reader, Sources};
use crate::watchdog::Watchdog;

/// Commands that can wait for the one that is running.
const MAX_WAITING_COMMANDS: usize = 16;
/// Updates of commands kept until they are written to a connection.
const MAX_UNSENT_UPDATES: usize = 64;
/// See the rules above.
const MAX_KEEP_AWAKE: Duration = Duration::from_secs(24 * 3600);

/// How long the agent may take to stop. A pause under way has to end before it
/// can be undone, and that includes stopping the model.
const STOP_LIMIT: Duration = Duration::from_secs(15);
/// How long the last messages may take to be written.
const FAREWELL_LIMIT: Duration = Duration::from_secs(2);

/// Runs the agent until `shutdown` is cancelled. An error means that it cannot
/// work, or that one of its parts broke: whoever started it starts it again.
pub async fn run(
    settings: Settings,
    power: Arc<dyn Power>,
    clocks: Clocks,
    watchdog: Watchdog,
    shutdown: CancellationToken,
) -> anyhow::Result<()> {
    settings.validate()?;
    if let Err(error) = std::fs::create_dir_all(&settings.state_dir) {
        // The node still has to go off when idle. Commands will be refused.
        tracing::error!(%error, path = %settings.state_dir.display(), "cannot create the directory of the command journal");
    }
    let LlamaSwap {
        handle,
        updates,
        _watcher,
    } = llama_swap::follow(&settings)?;
    let link = Link::open(&settings)?;
    let agent = Agent::new(&settings, power, clocks, handle)?;
    agent.run(updates, link, watchdog, shutdown).await
}

/// Why a command does not run.
const STOPPING: &str = "the agent is stopping";

/// The end of a job.
enum Done {
    /// The announcement of a shutdown was written, or never will be.
    Announced {
        attempt: u64,
        written: bool,
    },
    Checked {
        attempt: u64,
        in_flight: Option<u32>,
        wake_on_lan: Option<bool>,
    },
    Paused(PauseOutcome),
    PowerOff(Result<(), String>),
    Resumed,
    Decided(Decision),
    /// llama-swap was restarted, for this command or by the agent itself.
    Restarted {
        command_id: Option<String>,
        result: Result<(), String>,
    },
    /// The outcome of a command is in the journal.
    Finished(CommandUpdate),
    /// The update with this number was written to the connection, or never
    /// will be.
    Reported {
        number: u64,
        written: bool,
    },
}

struct Agent {
    clocks: Clocks,
    timings: Timings,
    power: Arc<dyn Power>,
    llama_swap: Handle,
    executor: Arc<Mutex<Executor>>,
    sources: Sources,
    reader: Arc<Mutex<Reader>>,

    hello: Hello,
    kernel: Option<String>,
    /// The uptime when the agent started, at `started`; zero if it could not
    /// be read.
    first_uptime: Duration,
    started: UnixMs,

    idle: IdleTracker,
    sequence: Sequence,
    /// Counts the sequences, to recognise an answer meant for an older one.
    attempt: u64,

    /// What llama-swap is doing; why it is not known if it does not answer.
    inference: Result<InferenceState, String>,
    /// Since when there has been no answer at all, not even a refusal.
    down_since: Option<UnixMs>,
    /// It has been restarted in this period without answers.
    restarted: bool,
    wake_on_lan: Option<bool>,
    last_error: Option<String>,

    outbox: Option<Outbox>,
    /// Updates not known to have been written, with a number for each.
    unsent: VecDeque<(u64, CommandUpdate)>,
    next_update: u64,
    last_heartbeat: UnixMs,
    /// `None`: the sensors are to be read as soon as possible.
    last_telemetry: Option<UnixMs>,
    /// The `until` of the last `keep_awake`, as the gateway has written it.
    kept_until: Option<UnixMs>,

    waiting: VecDeque<SignedCommand>,
    /// A command is being decided on or is running.
    busy: bool,
    /// The id of the command that is running.
    running: Option<String>,

    stopping: bool,
    jobs: JoinSet<Done>,
    /// Kept apart: a sensor that cannot be read must not stop the agent.
    readings: JoinSet<Telemetry>,
}

impl Agent {
    fn new(
        settings: &Settings,
        power: Arc<dyn Power>,
        clocks: Clocks,
        llama_swap: Handle,
    ) -> anyhow::Result<Self> {
        let sources = Sources::new(settings);
        let timings = settings.timings;
        let executor = Executor::new(
            settings.verifying_keys()?,
            settings.node_id.clone(),
            settings.state_dir.join("commands.jsonl"),
            Arc::clone(&power),
            Arc::clone(&clocks.wall),
        );
        let now = clocks.monotonic.now();
        Ok(Self {
            hello: hello(settings, &sources, settings.node_id.clone())?,
            kernel: sources.kernel(),
            first_uptime: Duration::from_secs(sources.uptime_s().unwrap_or(0)),
            started: now,
            idle: IdleTracker::new(
                ms(timings.idle_timeout_ms),
                ms(timings.orphan_timeout_ms),
                now,
            ),
            sequence: Sequence::new(ms(timings.settle_ms), ms(timings.power_off_grace_ms)),
            attempt: 0,
            inference: Err("not asked yet".to_owned()),
            down_since: None,
            restarted: false,
            wake_on_lan: None,
            last_error: None,
            outbox: None,
            unsent: VecDeque::new(),
            next_update: 0,
            last_heartbeat: now,
            last_telemetry: None,
            kept_until: None,
            waiting: VecDeque::new(),
            busy: false,
            running: None,
            stopping: false,
            jobs: JoinSet::new(),
            readings: JoinSet::new(),
            reader: Arc::new(Mutex::new(Reader::new(sources.clone()))),
            sources,
            executor: Arc::new(Mutex::new(executor)),
            llama_swap,
            clocks,
            timings,
            power,
        })
    }

    async fn run(
        mut self,
        mut updates: mpsc::Receiver<Update>,
        mut link: Link,
        mut watchdog: Watchdog,
        shutdown: CancellationToken,
    ) -> anyhow::Result<()> {
        let mut tick = interval(ms(self.timings.tick_ms));
        tick.set_missed_tick_behavior(MissedTickBehavior::Delay);
        let mut deadline = Instant::now();
        watchdog.ready();
        tracing::info!(node = %self.hello.node_id, version = self.hello.agent_version, "agent started");
        while !(self.stopping && self.is_settled()) {
            // In this order: what may keep the node on is heard before what
            // would switch it off.
            tokio::select! {
                biased;
                () = shutdown.cancelled(), if !self.stopping => {
                    deadline = Instant::now() + STOP_LIMIT;
                    self.stop();
                }
                () = sleep_until(deadline), if self.stopping => {
                    tracing::warn!("stopping before everything under way has ended");
                    break;
                }
                update = updates.recv() => {
                    self.llama_swap_said(update.context("the llama-swap watcher is gone")?);
                }
                _ = tick.tick() => {
                    watchdog.alive();
                    self.tick();
                }
                event = link.events.recv() => match event.context("the link is gone")? {
                    Event::Opened(outbox) => self.opened(outbox),
                    Event::Message(message) => self.gateway_said(message),
                    Event::Closed => self.closed(),
                },
                Some(done) = self.jobs.join_next() => {
                    // A decision or its execution broke half way.
                    self.done(done.context("a job of the agent broke")?);
                }
                Some(reading) = self.readings.join_next() => self.read(reading),
            }
        }
        tracing::info!("agent stopped");
        self.outbox = None;
        link.finish(FAREWELL_LIMIT).await;
        Ok(())
    }

    fn now(&self) -> UnixMs {
        self.clocks.monotonic.now()
    }

    fn stop(&mut self) {
        self.stopping = true;
        for command in std::mem::take(&mut self.waiting) {
            self.report(refused(&command, STOPPING));
        }
        self.step(Input::Stop);
    }

    /// Nothing under way needs the agent any more.
    fn is_settled(&self) -> bool {
        let is_over = self.sequence.reason().is_none() || self.sequence.is_going_down();
        is_over && self.jobs.is_empty()
    }

    fn tick(&mut self) {
        let now = self.now();
        if between(self.last_heartbeat, now) >= ms(self.timings.heartbeat_ms) {
            self.last_heartbeat = now;
            let uptime_s = self.uptime_s();
            self.send(AgentMessage::Heartbeat { uptime_s });
        }
        let is_due = self
            .last_telemetry
            .is_none_or(|last| between(last, now) >= ms(self.timings.telemetry_ms));
        // One at a time: a disk can take its time.
        if is_due && self.readings.is_empty() {
            self.last_telemetry = Some(now);
            let reader = Arc::clone(&self.reader);
            self.readings.spawn_blocking(move || locked(&reader).read());
        }
        self.step(Input::Tick);
        if self.stopping || self.sequence.reason().is_some() {
            return;
        }
        self.restart_silent_llama_swap(now);
        if let Verdict::PowerOff { trigger, reason } = self.idle.verdict(now) {
            self.power_off(trigger, reason);
        }
    }

    fn uptime_s(&self) -> u64 {
        (self.first_uptime + between(self.started, self.now())).as_secs()
    }

    // llama-swap.

    fn llama_swap_said(&mut self, update: Update) {
        let now = self.now();
        let in_flight = match update {
            Update::Answering(state) => {
                if let Err(why) = &self.inference {
                    tracing::info!(before = why, "llama-swap answers");
                }
                self.down_since = None;
                self.restarted = false;
                self.idle.inference(Some(&state), now);
                let in_flight = state.in_flight;
                self.inference = Ok(state);
                Some(in_flight)
            }
            Update::Silent { answered, why } => {
                tracing::warn!(why, "llama-swap does not answer");
                self.down_since = if answered {
                    None
                } else {
                    self.down_since.or(Some(now))
                };
                self.failed("llama-swap", &why);
                self.idle.inference(None, now);
                self.inference = Err(why);
                None
            }
        };
        self.send_inference();
        self.step(Input::LlamaSwap(in_flight));
    }

    fn restart_silent_llama_swap(&mut self, now: UnixMs) {
        let is_long = self
            .down_since
            .is_some_and(|since| between(since, now) >= ms(self.timings.llama_swap_restart_ms));
        if is_long && !self.restarted && !self.busy {
            self.restarted = true;
            tracing::warn!("restarting llama-swap, which does not answer");
            self.restart_llama_swap(None);
        }
    }

    fn restart_llama_swap(&mut self, command_id: Option<String>) {
        let power = Arc::clone(&self.power);
        self.jobs.spawn_blocking(move || Done::Restarted {
            command_id,
            result: power
                .restart_service(Service::LlamaSwap)
                .map_err(|error| error.to_string()),
        });
    }

    /// What the gateway is told: a llama-swap that does not answer is not
    /// ready, and then the rest means nothing.
    fn send_inference(&mut self) {
        let state = match &self.inference {
            Ok(state) => state.clone(),
            Err(_) => InferenceState {
                ready: false,
                models: Vec::new(),
                in_flight: 0,
            },
        };
        self.send(AgentMessage::Inference(state));
    }

    // The gateway.

    /// Writes to the connection, if there is one.
    fn send(&mut self, message: AgentMessage) {
        if let Some(outbox) = &self.outbox
            && outbox.send(message).is_err()
        {
            self.give_up_connection();
        }
    }

    fn give_up_connection(&mut self) {
        tracing::warn!("the gateway does not read: closing the connection");
        self.outbox = None;
    }

    fn opened(&mut self, outbox: Outbox) {
        tracing::info!("connected to the gateway");
        self.outbox = Some(outbox);
        self.send(AgentMessage::Hello(self.hello.clone()));
        if let Some(reason) = self.sequence.reason() {
            let reason = reason.to_owned();
            self.send(AgentMessage::ShuttingDown { reason });
        }
        self.send_inference();
        for (number, update) in self.unsent.clone() {
            self.send_update(number, update);
        }
        // It knows nothing of the sensors yet.
        self.last_telemetry = None;
    }

    fn closed(&mut self) {
        self.outbox = None;
        self.step(Input::LinkLost);
    }

    fn gateway_said(&mut self, message: GatewayMessage) {
        match message {
            GatewayMessage::Welcome(welcome) => self.welcomed(&welcome),
            GatewayMessage::KeepAwake { reason, until } => self.keep_awake(reason, until),
            GatewayMessage::Command(command) => self.received(command),
        }
    }

    fn keep_awake(&mut self, reason: String, until: UnixMs) {
        let now = self.now();
        let repeated = self.kept_until == Some(until) && self.idle.kept_awake_by(now).is_some();
        self.kept_until = Some(until);
        let left = between(self.clocks.wall.now(), until);
        if left.is_zero() {
            let ended = self.idle.end_keep_awake(now);
            if until > UnixMs(0) {
                tracing::warn!("a keep_awake arrived when it had already expired");
            }
            if ended {
                tracing::info!("the gateway no longer keeps the node on");
            }
            return;
        }
        if left > MAX_KEEP_AWAKE {
            tracing::warn!(
                asked_s = left.as_secs(),
                "a keep_awake is cut to a day: it is too long, or the clock is wrong"
            );
        }
        let until = after(now, left.min(MAX_KEEP_AWAKE));
        self.idle.keep_awake(reason, until);
        if repeated {
            return;
        }
        tracing::info!(
            reason = self.idle.kept_awake_by(now),
            for_s = left.as_secs(),
            "the gateway keeps the node on"
        );
        self.step(Input::KeepAwake);
    }

    fn welcomed(&mut self, welcome: &Welcome) {
        for name in self.timings.welcome(welcome) {
            tracing::warn!(name, "a value of the welcome makes no sense and is ignored");
        }
        self.idle.set_timeouts(
            ms(self.timings.idle_timeout_ms),
            ms(self.timings.orphan_timeout_ms),
        );
    }

    // Commands.

    fn received(&mut self, command: SignedCommand) {
        let objection = if self.stopping {
            Some(STOPPING)
        } else if self.waiting.len() >= MAX_WAITING_COMMANDS {
            Some("too many commands are waiting")
        } else {
            None
        };
        if let Some(why) = objection {
            self.report(refused(&command, why));
            return;
        }
        self.waiting.push_back(command);
        self.next_command();
    }

    fn next_command(&mut self) {
        if self.busy {
            return;
        }
        let Some(command) = self.waiting.pop_front() else {
            return;
        };
        self.busy = true;
        self.idle.operation(true);
        let executor = Arc::clone(&self.executor);
        let sources = self.sources.clone();
        let in_flight = self.inference.as_ref().ok().map(|state| state.in_flight);
        let shutting_down = self.sequence.reason().is_some();
        self.jobs.spawn_blocking(move || {
            let situation = Situation {
                in_flight,
                wake_on_lan: sources.wake_on_lan(),
                shutting_down,
            };
            Done::Decided(locked(&executor).handle(&command, &situation))
        });
    }

    fn decided(&mut self, decision: Decision) {
        let (command_id, action) = match decision {
            Decision::Refused(update) => {
                self.report(update);
                self.command_over();
                return;
            }
            Decision::Accepted { command_id, action } => (command_id, action),
        };
        self.report(CommandUpdate {
            command_id: command_id.clone(),
            status: CommandStatus::Accepted,
            message: None,
        });
        match action {
            CommandAction::Shutdown { .. } if self.stopping => {
                self.running = Some(command_id.clone());
                self.finish_command(command_id, Err(STOPPING.to_owned()));
            }
            // From here on it belongs to the sequence.
            CommandAction::Shutdown { reason, force } => {
                let id = command_id;
                self.power_off(Trigger::Command { id, force }, reason);
                self.command_over();
            }
            CommandAction::RestartService {
                service: Service::LlamaSwap,
            } => {
                self.running = Some(command_id.clone());
                self.restart_llama_swap(Some(command_id));
            }
            CommandAction::CollectDiagnostics => {
                self.running = Some(command_id.clone());
                let text = self.diagnostics();
                self.finish_command(command_id, Ok(Some(text)));
            }
        }
    }

    fn command_over(&mut self) {
        self.busy = false;
        self.running = None;
        self.idle.operation(false);
        self.next_command();
    }

    /// Writes the outcome in the journal, then reports it.
    fn finish_command(&mut self, command_id: String, result: Result<Option<String>, String>) {
        let executor = Arc::clone(&self.executor);
        self.jobs
            .spawn_blocking(move || Done::Finished(locked(&executor).finish(&command_id, result)));
    }

    fn diagnostics(&self) -> String {
        Diagnostics {
            kernel: self.kernel.as_deref(),
            uptime_s: self.uptime_s(),
            llama_swap: self.inference.as_ref().map_err(String::as_str),
            last_error: self.last_error.as_deref(),
        }
        .text()
    }

    /// Tells the gateway about a command, now or when it is back.
    fn report(&mut self, update: CommandUpdate) {
        if self.unsent.len() >= MAX_UNSENT_UPDATES {
            self.unsent.pop_front();
        }
        let number = self.next_update;
        self.next_update += 1;
        self.unsent.push_back((number, update.clone()));
        self.send_update(number, update);
    }

    /// It stays among the unsent ones until it has been written.
    fn send_update(&mut self, number: u64, update: CommandUpdate) {
        let Some(outbox) = &self.outbox else {
            return;
        };
        let Ok(confirmation) = outbox.send_confirmed(AgentMessage::CommandUpdate(update)) else {
            self.give_up_connection();
            return;
        };
        self.jobs.spawn(async move {
            Done::Reported {
                number,
                written: confirmation.await.is_ok(),
            }
        });
    }

    // Powering off.

    fn power_off(&mut self, trigger: Trigger, reason: String) {
        self.attempt += 1;
        tracing::info!(?trigger, reason, "powering the node off");
        let linked = self.outbox.is_some();
        let actions = self.sequence.start(trigger, reason, linked);
        self.act(actions);
    }

    fn step(&mut self, input: Input) {
        let actions = self.sequence.step(input, self.now());
        self.act(actions);
    }

    fn act(&mut self, actions: Vec<Action>) {
        for action in actions {
            match action {
                Action::Announce { reason } => self.announce(reason),
                Action::Check => self.check(),
                Action::Pause(condition) => {
                    let llama_swap = self.llama_swap.clone();
                    self.jobs
                        .spawn(async move { Done::Paused(llama_swap.pause(condition).await) });
                }
                Action::PowerOff => {
                    let power = Arc::clone(&self.power);
                    self.jobs.spawn_blocking(move || {
                        Done::PowerOff(power.power_off().map_err(|error| error.to_string()))
                    });
                }
                Action::Resume => {
                    let llama_swap = self.llama_swap.clone();
                    self.jobs.spawn(async move {
                        llama_swap.resume().await;
                        Done::Resumed
                    });
                }
                Action::Done { command } => {
                    tracing::info!("the machine is going down");
                    if let Some(id) = command {
                        self.finish_command(id, Ok(None));
                    }
                }
                Action::Cancelled { why, command } => self.cancelled(why, command),
            }
        }
    }

    fn announce(&mut self, reason: String) {
        let message = AgentMessage::ShuttingDown { reason };
        let confirmation = self
            .outbox
            .as_ref()
            .and_then(|outbox| outbox.send_confirmed(message).ok());
        let Some(confirmation) = confirmation else {
            self.give_up_connection();
            self.step(Input::LinkLost);
            return;
        };
        let attempt = self.attempt;
        self.jobs.spawn(async move {
            Done::Announced {
                attempt,
                written: confirmation.await.is_ok(),
            }
        });
    }

    fn check(&mut self) {
        let attempt = self.attempt;
        let sources = self.sources.clone();
        let llama_swap = self.llama_swap.clone();
        self.jobs.spawn(async move {
            // The count last: it is what can change at any moment.
            let wake_on_lan = tokio::task::spawn_blocking(move || sources.wake_on_lan()).await;
            Done::Checked {
                attempt,
                wake_on_lan: wake_on_lan.ok().flatten(),
                in_flight: llama_swap.check().await,
            }
        });
    }

    fn cancelled(&mut self, why: String, command: Option<String>) {
        tracing::warn!(why, "the node stays on");
        self.idle.restart(self.now());
        self.send(AgentMessage::ShutdownCancelled);
        // The gateway has ignored what it was told in the meantime.
        self.send_inference();
        if let Some(id) = command {
            self.finish_command(id, Err(why));
        }
    }

    // The ends of the jobs.

    fn done(&mut self, done: Done) {
        match done {
            Done::Announced { attempt, written } => {
                if attempt == self.attempt {
                    self.step(if written {
                        Input::Announced
                    } else {
                        Input::LinkLost
                    });
                }
            }
            Done::Checked {
                attempt,
                in_flight,
                wake_on_lan,
            } => {
                self.wakes_on_lan(wake_on_lan);
                if attempt == self.attempt {
                    self.step(Input::Checked {
                        in_flight,
                        wake_on_lan,
                    });
                }
            }
            Done::Paused(outcome) => {
                if let PauseOutcome::Refused(error) = &outcome {
                    tracing::warn!(error, "llama-swap refuses to be paused");
                    self.failed("pause of llama-swap", error);
                }
                self.step(Input::Paused(outcome));
            }
            Done::PowerOff(result) => {
                if let Err(error) = &result {
                    tracing::warn!(error, "the power-off returned an error");
                    self.failed("power-off", error);
                }
                self.step(Input::PowerOff(result));
            }
            Done::Resumed => self.step(Input::Resumed),
            Done::Decided(decision) => self.decided(decision),
            Done::Restarted { command_id, result } => {
                if let Err(error) = &result {
                    self.failed("restart of llama-swap", error);
                }
                if let Some(id) = command_id {
                    self.finish_command(id, result.map(|()| None));
                }
            }
            Done::Finished(update) => {
                let was_running = self.running.as_ref() == Some(&update.command_id);
                self.report(update);
                if was_running {
                    // Not a shutdown: that one belongs to the sequence.
                    self.idle.needed(self.now());
                    self.command_over();
                }
            }
            Done::Reported { number, written } => {
                if written {
                    self.unsent.retain(|(unsent, _)| *unsent != number);
                }
            }
        }
    }

    fn read(&mut self, reading: Result<Telemetry, JoinError>) {
        match reading {
            Ok(telemetry) => {
                self.wakes_on_lan(telemetry.wake_on_lan);
                self.send(AgentMessage::Telemetry(telemetry));
            }
            Err(error) => tracing::error!(%error, "the sensors could not be read"),
        }
    }

    fn wakes_on_lan(&mut self, enabled: Option<bool>) {
        if enabled == Some(false) && self.wake_on_lan != enabled {
            tracing::error!("Wake-on-LAN is disabled: the node will not go off by itself");
        }
        self.wake_on_lan = enabled;
        self.idle.wake_on_lan(enabled);
    }

    /// Remembers it for the diagnostics.
    fn failed(&mut self, what: &str, error: &str) {
        self.last_error = Some(format!("{what}: {error}"));
    }
}

fn hello(settings: &Settings, sources: &Sources, node_id: NodeId) -> anyhow::Result<Hello> {
    let path = &settings.boot_id_path;
    // Without it the gateway cannot tell a reboot from a reconnection.
    let boot_id = std::fs::read_to_string(path)
        .with_context(|| format!("cannot read the id of this boot in {}", path.display()))?;
    Ok(Hello {
        protocol_version: PROTOCOL_VERSION,
        node_id,
        boot_id: boot_id.trim().to_owned(),
        agent_version: env!("CARGO_PKG_VERSION").to_owned(),
        hostname: sources.hostname().unwrap_or_else(|| "unknown".to_owned()),
    })
}

fn ms(milliseconds: u64) -> Duration {
    Duration::from_millis(milliseconds)
}

/// What it guards is whole even if a thread broke while holding it: the
/// journal is read again from the disk, and the sensors every time.
fn locked<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

#[cfg(test)]
#[allow(clippy::unwrap_used, reason = "tests")]
mod tests;
