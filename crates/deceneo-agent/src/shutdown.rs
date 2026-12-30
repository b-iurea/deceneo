//! The power-off sequence: a state machine with no I/O.
//!
//! [`Sequence`] is told what happened ([`Input`]) and answers with what to do
//! next ([`Action`]). It is the same for a node that is idle and for a signed
//! command. A mistake here costs more than anywhere else in the agent, so the
//! rules are in one place and are tested in every order things can happen.
//!
//! ```text
//! Announcing ─▶ Settling ─▶ Checking ─▶ Pausing ─▶ PoweringOff ─▶ Off
//!     │            │           │           │            │ error     │ grace
//!     │            │           │           ▼            ▼           │ time
//!     │            │           │        Resuming ◀──────────────────┘
//!     ▼            ▼           ▼           ▼
//! cancelled    cancelled   cancelled   cancelled
//! ```
//!
//! Without a connection it begins at `Checking`.
//!
//! # Rules
//!
//! - **Announce, settle, check, pause, power off.** The gateway must know
//!   before llama-swap starts to refuse calls: the two travel on different
//!   connections and a refusal can overtake the announcement. So the sequence
//!   waits until the announcement is written, then for the settle time, in
//!   which the calls the gateway had already sent arrive. If there is no
//!   connection when the sequence starts there is nobody to wait for.
//! - **Nothing may be in flight when llama-swap is paused**, because pausing
//!   cuts what is running. The count comes from a fresh snapshot, read last.
//! - **Until `power_off` is called, a request or a `keep_awake` stops the
//!   sequence**, and so does a count that cannot be read. A pause already on
//!   its way is waited for and undone. Three triggers are different:
//!   [`Trigger::Orphan`] goes on when the count cannot be read, which is why it
//!   started, and stops if it can; [`Trigger::Unseen`] goes on whether it can
//!   be read or not, unless it says that there is a request; a command with
//!   `force` goes on whatever llama-swap is doing, because the operator said
//!   so.
//! - **Only a count that can be read says that llama-swap is back.** Not a
//!   pause that succeeds: nobody would know more about the requests than
//!   before, and the node would stay on for ever.
//! - **A pause that is refused does not stop it.** Nothing was in flight a
//!   moment ago and the gateway sends nothing more: a llama-swap that cannot
//!   be paused would otherwise keep the node on for ever. A pause that got no
//!   answer does stop it, because nobody knows what llama-swap is doing. The
//!   first two triggers above go on without it.
//! - **No fault may stop it for ever.** What stops it is somebody who needs the
//!   node, or a fault. After a fault the next sequence can end the same way, so
//!   there has to be a trigger that this fault does not stop: that is
//!   [`Trigger::Unseen`]. Only `power_off` itself can fail without end, and
//!   then there is nothing else to try.
//! - **A node that could not be switched on again is not switched off**,
//!   whatever the trigger, `force` included.
//! - **A shutdown that does not happen is cancelled, not repeated**: if
//!   `power_off` fails, or the machine is still up when the grace time is
//!   over, llama-swap is resumed first and then the cancellation is announced,
//!   so nobody is told of a node that would still refuse calls.
//! - **Once `power_off` is called nothing is undone when the agent is asked to
//!   stop**: that is the machine going down. An error of `power_off` changes
//!   nothing then, because it can come from the shutdown itself, which also
//!   stops the program that asked for it.

use std::time::Duration;

use deceneo_proto::UnixMs;

use crate::clock::after;

/// Why the node is being powered off. It decides what can stop it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Trigger {
    /// No requests for the idle timeout.
    Idle,
    /// The requests in flight have been unknown for the orphan timeout.
    Orphan,
    /// No request seen for the two timeouts together, while llama-swap came and
    /// went or power-offs were given up.
    Unseen,
    /// A signed command.
    Command { id: String, force: bool },
}

/// What must be true of the requests in flight for a pause, which cuts them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PauseIf {
    /// There are none, and that is known.
    Idle,
    /// There are none as far as anybody knows.
    NotBusy,
    Always,
}

/// How the pause of llama-swap went.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PauseOutcome {
    Paused,
    /// Not even tried: this many requests were in flight.
    Busy(u32),
    /// Not even tried: how many were in flight was not known any more.
    Unknown,
    /// llama-swap answered with an error.
    Refused(String),
    /// No answer. It may be paused all the same.
    Failed(String),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Input {
    /// The announcement has been written to the connection.
    Announced,
    /// The connection with the gateway is gone.
    LinkLost,
    /// llama-swap reported by itself: the requests in flight, or `None` if it
    /// has stopped answering.
    LlamaSwap(Option<u32>),
    /// The gateway wants the node on.
    KeepAwake,
    /// The answer to [`Action::Check`]; `in_flight` is `None` if no fresh
    /// snapshot could be read.
    Checked {
        in_flight: Option<u32>,
        wake_on_lan: Option<bool>,
    },
    /// The answer to [`Action::Pause`].
    Paused(PauseOutcome),
    /// The answer to [`Action::PowerOff`].
    PowerOff(Result<(), String>),
    /// The answer to [`Action::Resume`]: it has been tried, and is tried again
    /// elsewhere if it failed.
    Resumed,
    /// Time has passed.
    Tick,
    /// The agent is asked to stop.
    Stop,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Action {
    /// Tell the gateway, and answer [`Input::Announced`] once it is written.
    Announce {
        reason: String,
    },
    /// Read whether the node can be woken, then a fresh snapshot.
    Check,
    Pause(PauseIf),
    PowerOff,
    Resume,
    /// `power_off` went through. `command` is the one to report on.
    Done {
        command: Option<String>,
    },
    /// The node stays on: tell the gateway, and count the idle time from zero.
    /// `command` is the one to report as failed.
    Cancelled {
        why: String,
        command: Option<String>,
    },
}

#[derive(Debug, Clone, PartialEq, Eq)]
enum Phase {
    /// The announcement is on its way to the connection.
    Announcing,
    Settling {
        until: UnixMs,
    },
    Checking,
    /// `cancelled` says why, if something came up in the meantime: the pause
    /// is waited for and then undone.
    Pausing {
        cancelled: Option<String>,
    },
    /// `leaving`: the agent has been asked to stop in the meantime.
    PoweringOff {
        leaving: bool,
    },
    /// The machine is going down. `until` is when to stop believing it; `None`
    /// once the agent has been asked to stop, which proves it.
    Off {
        until: Option<UnixMs>,
    },
    /// Cancelled for the reason `why`: llama-swap is being resumed.
    Resuming {
        why: String,
    },
}

/// A sequence under way.
#[derive(Debug, Clone)]
struct Run {
    trigger: Trigger,
    reason: String,
    phase: Phase,
}

#[derive(Debug, Clone)]
pub struct Sequence {
    settle: Duration,
    grace: Duration,
    run: Option<Run>,
}

impl Sequence {
    /// `settle`: how long the calls already sent may take to arrive. `grace`:
    /// how long the machine may take to go down after `power_off`.
    pub fn new(settle: Duration, grace: Duration) -> Self {
        Self {
            settle,
            grace,
            run: None,
        }
    }

    /// Why the node is being powered off, while it is.
    pub fn reason(&self) -> Option<&str> {
        self.run.as_ref().map(|run| run.reason.as_str())
    }

    /// The machine is going down, as far as anybody can tell.
    pub fn is_going_down(&self) -> bool {
        self.run
            .as_ref()
            .is_some_and(|run| matches!(run.phase, Phase::Off { .. }))
    }

    /// Begins. `linked`: there is a connection to announce it on. A sequence
    /// that is already running goes on as it was.
    pub fn start(&mut self, trigger: Trigger, reason: String, linked: bool) -> Vec<Action> {
        if self.run.is_some() {
            return Vec::new();
        }
        let (phase, action) = if linked {
            let announce = Action::Announce {
                reason: reason.clone(),
            };
            (Phase::Announcing, announce)
        } else {
            (Phase::Checking, Action::Check)
        };
        self.run = Some(Run {
            trigger,
            reason,
            phase,
        });
        vec![action]
    }

    pub fn step(&mut self, input: Input, now: UnixMs) -> Vec<Action> {
        let Some(run) = &mut self.run else {
            return Vec::new();
        };
        if let Some(why) = run.objection(&input) {
            match &mut run.phase {
                Phase::Announcing | Phase::Settling { .. } | Phase::Checking => {
                    return self.cancel(why);
                }
                Phase::Pausing { cancelled } => {
                    cancelled.get_or_insert(why);
                    return Vec::new();
                }
                // Too late, or already cancelled.
                Phase::PoweringOff { .. } | Phase::Off { .. } | Phase::Resuming { .. } => {}
            }
        }
        match (&mut run.phase, input) {
            (Phase::Announcing, Input::Announced | Input::LinkLost) => {
                if self.settle.is_zero() {
                    return run.check();
                }
                run.phase = Phase::Settling {
                    until: after(now, self.settle),
                };
                Vec::new()
            }
            (Phase::Settling { until }, Input::Tick) if now >= *until => run.check(),
            (
                Phase::Checking,
                Input::Checked {
                    in_flight,
                    wake_on_lan,
                },
            ) => match run.refusal(in_flight, wake_on_lan) {
                Some(why) => self.cancel(why),
                None => {
                    run.phase = Phase::Pausing { cancelled: None };
                    vec![Action::Pause(run.pause_if())]
                }
            },
            (Phase::Pausing { cancelled }, Input::Paused(outcome)) => {
                let cancelled = cancelled.take();
                self.paused(cancelled, outcome)
            }
            (Phase::PoweringOff { leaving }, Input::Stop) => {
                *leaving = true;
                Vec::new()
            }
            (Phase::PoweringOff { leaving }, Input::PowerOff(Ok(()))) => {
                run.phase = Phase::Off {
                    until: (!*leaving).then(|| after(now, self.grace)),
                };
                vec![Action::Done {
                    command: run.command(),
                }]
            }
            // Nobody can say how it went: a command is left without an outcome.
            (Phase::PoweringOff { leaving: true }, Input::PowerOff(Err(_))) => {
                run.phase = Phase::Off { until: None };
                Vec::new()
            }
            (Phase::PoweringOff { leaving: false }, Input::PowerOff(Err(error))) => {
                run.resume(format!("the power-off failed: {error}"))
            }
            (Phase::Off { until }, Input::Stop) => {
                *until = None;
                Vec::new()
            }
            (Phase::Off { until: Some(until) }, Input::Tick) if now >= *until => {
                let why = format!(
                    "the machine is still up {} s after the power-off",
                    self.grace.as_secs()
                );
                let actions = run.resume(why);
                // The outcome of the command has been reported.
                run.trigger = Trigger::Idle;
                actions
            }
            (Phase::Resuming { why }, Input::Resumed) => {
                let why = std::mem::take(why);
                self.cancel(why)
            }
            _ => Vec::new(),
        }
    }

    fn paused(&mut self, cancelled: Option<String>, outcome: PauseOutcome) -> Vec<Action> {
        let Some(run) = &mut self.run else {
            return Vec::new();
        };
        let goes_on_without =
            run.is_forced() || matches!(run.trigger, Trigger::Orphan | Trigger::Unseen);
        match (cancelled, outcome) {
            // Never paused: nothing to undo.
            (Some(why), PauseOutcome::Busy(_) | PauseOutcome::Unknown) => self.cancel(why),
            (None, PauseOutcome::Busy(count)) => self.cancel(in_flight_text(count)),
            (None, PauseOutcome::Unknown) => self.cancel(COUNT_UNKNOWN.to_owned()),
            (Some(why), _) => run.resume(why),
            (None, PauseOutcome::Failed(error)) if !goes_on_without => {
                run.resume(format!("llama-swap could not be paused: {error}"))
            }
            (None, _) => {
                run.phase = Phase::PoweringOff { leaving: false };
                vec![Action::PowerOff]
            }
        }
    }

    /// It is over and the node stays on. Only when llama-swap is not paused.
    fn cancel(&mut self, why: String) -> Vec<Action> {
        let command = self.run.take().and_then(|run| run.command());
        vec![Action::Cancelled { why, command }]
    }
}

const ANSWERS_AGAIN: &str = "llama-swap answers again";
const COUNT_UNKNOWN: &str = "the requests in flight are unknown";

fn in_flight_text(count: u32) -> String {
    format!("{count} requests in flight")
}

impl Run {
    fn is_forced(&self) -> bool {
        matches!(self.trigger, Trigger::Command { force: true, .. })
    }

    fn pause_if(&self) -> PauseIf {
        match self.trigger {
            Trigger::Command { force: true, .. } => PauseIf::Always,
            Trigger::Orphan | Trigger::Unseen => PauseIf::NotBusy,
            Trigger::Idle | Trigger::Command { force: false, .. } => PauseIf::Idle,
        }
    }

    fn command(&self) -> Option<String> {
        match &self.trigger {
            Trigger::Command { id, .. } => Some(id.clone()),
            Trigger::Idle | Trigger::Orphan | Trigger::Unseen => None,
        }
    }

    /// Whether `input` is a reason to keep the node on, up to `power_off`.
    fn objection(&self, input: &Input) -> Option<String> {
        let why = match input {
            Input::Stop => "the agent is stopping",
            _ if self.is_forced() => return None,
            Input::KeepAwake => "the gateway asked to stay on",
            Input::LlamaSwap(Some(1..)) => "a request arrived",
            Input::LlamaSwap(Some(0)) if self.trigger == Trigger::Orphan => ANSWERS_AGAIN,
            _ => return None,
        };
        Some(why.to_owned())
    }

    /// What the final check finds against the power-off.
    fn refusal(&self, in_flight: Option<u32>, wake_on_lan: Option<bool>) -> Option<String> {
        if wake_on_lan == Some(false) {
            return Some(NOT_WAKEABLE.to_owned());
        }
        if self.is_forced() {
            return None;
        }
        match (&self.trigger, in_flight) {
            (Trigger::Orphan | Trigger::Unseen, None) => None,
            (Trigger::Orphan, Some(_)) => Some(ANSWERS_AGAIN.to_owned()),
            (_, Some(0)) => None,
            (_, Some(count)) => Some(in_flight_text(count)),
            (_, None) => Some(COUNT_UNKNOWN.to_owned()),
        }
    }

    fn check(&mut self) -> Vec<Action> {
        self.phase = Phase::Checking;
        vec![Action::Check]
    }

    fn resume(&mut self, why: String) -> Vec<Action> {
        self.phase = Phase::Resuming { why };
        vec![Action::Resume]
    }
}

/// Said of a node that is kept on, and of the command that wanted it off.
pub const NOT_WAKEABLE: &str = "Wake-on-LAN is disabled: nobody could switch the node on again";
