#![allow(clippy::unwrap_used, clippy::expect_used)]

//! The power-off sequence, step by step and in every order. No I/O, no waits.

use std::time::Duration;

use deceneo_agent::shutdown::{Action, Input, PauseIf, PauseOutcome, Sequence, Trigger};
use deceneo_proto::UnixMs;

const SETTLE: Duration = Duration::from_secs(1);
const GRACE: Duration = Duration::from_secs(120);

fn ms(at: i64) -> UnixMs {
    UnixMs(at)
}

fn command(force: bool) -> Trigger {
    Trigger::Command {
        id: "c1".to_owned(),
        force,
    }
}

fn announce() -> Vec<Action> {
    vec![Action::Announce {
        reason: "why".to_owned(),
    }]
}

fn cancelled(why: &str, command: Option<&str>) -> Vec<Action> {
    vec![Action::Cancelled {
        why: why.to_owned(),
        command: command.map(str::to_owned),
    }]
}

fn checked(in_flight: Option<u32>) -> Input {
    Input::Checked {
        in_flight,
        wake_on_lan: Some(true),
    }
}

/// A sequence that has just started, at 0, with a connection.
fn started(trigger: Trigger) -> Sequence {
    let mut sequence = Sequence::new(SETTLE, GRACE);
    assert_eq!(sequence.reason(), None);
    let actions = sequence.start(trigger, "why".to_owned(), true);
    assert_eq!(actions, announce());
    sequence
}

/// Settling since 0.
fn settling(trigger: Trigger) -> Sequence {
    let mut sequence = started(trigger);
    assert_eq!(sequence.step(Input::Announced, ms(0)), []);
    sequence
}

fn checking(trigger: Trigger) -> Sequence {
    let mut sequence = settling(trigger);
    assert_eq!(sequence.step(Input::Tick, ms(1000)), [Action::Check]);
    sequence
}

fn pausing(trigger: Trigger) -> Sequence {
    let in_flight = (trigger != Trigger::Orphan).then_some(0);
    let pause_if = match trigger {
        Trigger::Orphan | Trigger::Unseen => PauseIf::NotBusy,
        Trigger::Command { force: true, .. } => PauseIf::Always,
        _ => PauseIf::Idle,
    };
    let mut sequence = checking(trigger);
    assert_eq!(
        sequence.step(checked(in_flight), ms(1010)),
        [Action::Pause(pause_if)]
    );
    sequence
}

fn powering_off(trigger: Trigger) -> Sequence {
    let mut sequence = pausing(trigger);
    assert_eq!(
        sequence.step(Input::Paused(PauseOutcome::Paused), ms(1020)),
        [Action::PowerOff]
    );
    sequence
}

fn all_triggers() -> [Trigger; 5] {
    [
        Trigger::Idle,
        Trigger::Orphan,
        Trigger::Unseen,
        command(false),
        command(true),
    ]
}

#[test]
fn announces_settles_checks_pauses_and_powers_off() {
    for trigger in all_triggers() {
        let id = matches!(trigger, Trigger::Command { .. }).then(|| "c1".to_owned());
        let mut sequence = powering_off(trigger);
        assert_eq!(sequence.reason(), Some("why"));
        assert!(!sequence.is_going_down());
        assert_eq!(
            sequence.step(Input::PowerOff(Ok(())), ms(1030)),
            [Action::Done { command: id }]
        );
        assert!(sequence.is_going_down());
        assert_eq!(
            sequence.reason(),
            Some("why"),
            "repeated when the link is back"
        );
    }
}

#[test]
fn the_settle_time_counts_from_the_written_announcement() {
    let mut sequence = started(Trigger::Idle);
    // Not written yet: time alone does not move it.
    assert_eq!(sequence.step(Input::Tick, ms(60_000)), []);
    assert_eq!(sequence.step(Input::Announced, ms(60_000)), []);
    assert_eq!(sequence.step(Input::Tick, ms(60_999)), []);
    assert_eq!(sequence.step(Input::Tick, ms(61_000)), [Action::Check]);
    // Asked once.
    assert_eq!(sequence.step(Input::Tick, ms(62_000)), []);
}

#[test]
fn without_a_connection_there_is_nobody_to_wait_for() {
    let mut sequence = Sequence::new(SETTLE, GRACE);
    let actions = sequence.start(Trigger::Idle, "why".to_owned(), false);
    assert_eq!(actions, [Action::Check]);
    assert_eq!(sequence.reason(), Some("why"));

    // Lost once the sequence has begun, before the announcement was written or
    // after: the gateway was there a moment ago, and the calls it had already
    // sent may still arrive.
    for stage in [started, settling] {
        let mut sequence = stage(Trigger::Idle);
        assert_eq!(sequence.step(Input::LinkLost, ms(0)), []);
        assert_eq!(sequence.step(Input::Tick, ms(999)), []);
        assert_eq!(sequence.step(Input::Tick, ms(1000)), [Action::Check]);
    }
}

#[test]
fn a_settle_time_of_zero_is_no_wait() {
    let mut sequence = Sequence::new(Duration::ZERO, GRACE);
    sequence.start(Trigger::Idle, "why".to_owned(), true);
    assert_eq!(sequence.step(Input::Announced, ms(0)), [Action::Check]);
}

#[test]
fn a_request_or_a_keep_awake_cancels_until_the_pause() {
    for trigger in [Trigger::Idle, command(false)] {
        let id = (trigger != Trigger::Idle).then_some("c1");
        for stage in [started, settling, checking] {
            let mut sequence = stage(trigger.clone());
            assert_eq!(sequence.step(Input::LlamaSwap(Some(0)), ms(1000)), []);
            assert_eq!(
                sequence.step(Input::LlamaSwap(Some(1)), ms(1000)),
                cancelled("a request arrived", id)
            );
            assert_eq!(sequence.reason(), None);

            let mut sequence = stage(trigger.clone());
            assert_eq!(
                sequence.step(Input::KeepAwake, ms(1000)),
                cancelled("the gateway asked to stay on", id)
            );
            // It is over: what was on its way changes nothing.
            assert_eq!(sequence.step(checked(Some(0)), ms(1001)), []);
            assert_eq!(sequence.step(Input::Tick, ms(500_000)), []);
        }
    }
}

#[test]
fn the_fresh_snapshot_decides() {
    let mut sequence = checking(Trigger::Idle);
    assert_eq!(
        sequence.step(checked(Some(2)), ms(1010)),
        cancelled("2 requests in flight", None)
    );
    // Unknown is not zero.
    let mut sequence = checking(Trigger::Idle);
    assert_eq!(
        sequence.step(checked(None), ms(1010)),
        cancelled("the requests in flight are unknown", None)
    );
    let mut sequence = checking(command(false));
    assert_eq!(
        sequence.step(checked(None), ms(1010)),
        cancelled("the requests in flight are unknown", Some("c1"))
    );
}

#[test]
fn a_node_that_cannot_be_woken_is_not_powered_off_even_with_force() {
    for trigger in all_triggers() {
        let id = matches!(trigger, Trigger::Command { .. }).then_some("c1");
        let mut sequence = checking(trigger);
        let input = Input::Checked {
            in_flight: Some(0),
            wake_on_lan: Some(false),
        };
        assert_eq!(
            sequence.step(input, ms(1010)),
            cancelled(
                "Wake-on-LAN is disabled: nobody could switch the node on again",
                id
            )
        );
    }
    // Not readable is not disabled.
    let mut sequence = checking(Trigger::Idle);
    let input = Input::Checked {
        in_flight: Some(0),
        wake_on_lan: None,
    };
    assert_eq!(
        sequence.step(input, ms(1010)),
        [Action::Pause(PauseIf::Idle)]
    );
}

#[test]
fn force_goes_on_whatever_llama_swap_is_doing() {
    let mut sequence = started(command(true));
    assert_eq!(sequence.step(Input::LlamaSwap(Some(3)), ms(0)), []);
    assert_eq!(sequence.step(Input::KeepAwake, ms(0)), []);
    assert_eq!(sequence.step(Input::Announced, ms(0)), []);
    assert_eq!(sequence.step(Input::LlamaSwap(Some(3)), ms(10)), []);
    assert_eq!(sequence.step(Input::Tick, ms(1000)), [Action::Check]);
    assert_eq!(
        sequence.step(checked(None), ms(1010)),
        [Action::Pause(PauseIf::Always)]
    );
    assert_eq!(sequence.step(Input::LlamaSwap(Some(3)), ms(1015)), []);
    let failed = PauseOutcome::Failed("no answer".to_owned());
    assert_eq!(
        sequence.step(Input::Paused(failed), ms(1020)),
        [Action::PowerOff]
    );
}

#[test]
fn an_orphan_node_goes_off_unless_the_count_can_be_read_again() {
    let answers = "llama-swap answers again";
    // It stays silent: nothing stops the sequence.
    let mut sequence = started(Trigger::Orphan);
    assert_eq!(sequence.step(Input::LlamaSwap(None), ms(0)), []);

    for stage in [started, settling, checking] {
        let mut sequence = stage(Trigger::Orphan);
        assert_eq!(
            sequence.step(Input::LlamaSwap(Some(0)), ms(1000)),
            cancelled(answers, None)
        );
    }
    let mut sequence = checking(Trigger::Orphan);
    assert_eq!(
        sequence.step(checked(Some(0)), ms(1010)),
        cancelled(answers, None)
    );
    // Also while the pause is under way, however it ends: it is undone.
    for outcome in [
        PauseOutcome::Paused,
        PauseOutcome::Refused("404".to_owned()),
        PauseOutcome::Failed("no answer".to_owned()),
    ] {
        let mut sequence = pausing(Trigger::Orphan);
        assert_eq!(sequence.step(Input::LlamaSwap(Some(0)), ms(1015)), []);
        assert_eq!(
            sequence.step(Input::Paused(outcome.clone()), ms(1020)),
            [Action::Resume]
        );
        assert_eq!(
            sequence.step(Input::Resumed, ms(1030)),
            cancelled(answers, None)
        );
        // The pause alone says nothing of the requests, whatever its answer.
        let mut sequence = pausing(Trigger::Orphan);
        assert_eq!(
            sequence.step(Input::Paused(outcome), ms(1020)),
            [Action::PowerOff]
        );
    }
}

#[test]
fn an_unused_node_goes_off_whatever_llama_swap_does_but_serve() {
    // It comes back, or goes: neither matters any more.
    let mut sequence = started(Trigger::Unseen);
    for input in [Input::LlamaSwap(Some(0)), Input::LlamaSwap(None)] {
        assert_eq!(sequence.step(input, ms(0)), []);
    }
    for in_flight in [None, Some(0)] {
        for outcome in [
            PauseOutcome::Paused,
            PauseOutcome::Refused("404".to_owned()),
            PauseOutcome::Failed("no answer".to_owned()),
        ] {
            let mut sequence = checking(Trigger::Unseen);
            assert_eq!(
                sequence.step(checked(in_flight), ms(1010)),
                [Action::Pause(PauseIf::NotBusy)]
            );
            assert_eq!(sequence.step(Input::LlamaSwap(Some(0)), ms(1015)), []);
            assert_eq!(
                sequence.step(Input::Paused(outcome), ms(1020)),
                [Action::PowerOff]
            );
        }
    }
    // A request does, at any point, and so does who asks for the node.
    for stage in [started, settling, checking] {
        assert_eq!(
            stage(Trigger::Unseen).step(Input::LlamaSwap(Some(1)), ms(1000)),
            cancelled("a request arrived", None)
        );
        assert_eq!(
            stage(Trigger::Unseen).step(Input::KeepAwake, ms(1000)),
            cancelled("the gateway asked to stay on", None)
        );
    }
    assert_eq!(
        checking(Trigger::Unseen).step(checked(Some(2)), ms(1010)),
        cancelled("2 requests in flight", None)
    );
    assert_eq!(
        pausing(Trigger::Unseen).step(Input::Paused(PauseOutcome::Busy(1)), ms(1020)),
        cancelled("1 requests in flight", None)
    );
}

#[test]
fn a_pause_that_does_not_go_through_cancels() {
    // A request slipped in between the snapshot and the pause: llama-swap was
    // not touched, so there is nothing to undo.
    let mut sequence = pausing(Trigger::Idle);
    assert_eq!(
        sequence.step(Input::Paused(PauseOutcome::Busy(1)), ms(1020)),
        cancelled("1 requests in flight", None)
    );
    // The same when the count was lost.
    let mut sequence = pausing(Trigger::Idle);
    assert_eq!(
        sequence.step(Input::Paused(PauseOutcome::Unknown), ms(1020)),
        cancelled("the requests in flight are unknown", None)
    );
    // Failed: it may be paused all the same.
    let mut sequence = pausing(Trigger::Idle);
    let failed = PauseOutcome::Failed("no answer in time".to_owned());
    assert_eq!(
        sequence.step(Input::Paused(failed), ms(1020)),
        [Action::Resume]
    );
    assert_eq!(
        sequence.step(Input::Resumed, ms(1030)),
        cancelled("llama-swap could not be paused: no answer in time", None)
    );
}

#[test]
fn a_refused_pause_does_not_keep_the_node_on() {
    let refused = || Input::Paused(PauseOutcome::Refused("404".to_owned()));
    for trigger in all_triggers() {
        let mut sequence = pausing(trigger);
        assert_eq!(sequence.step(refused(), ms(1020)), [Action::PowerOff]);
    }
    // What came up in the meantime does.
    let mut sequence = pausing(Trigger::Idle);
    assert_eq!(sequence.step(Input::KeepAwake, ms(1015)), []);
    assert_eq!(sequence.step(refused(), ms(1020)), [Action::Resume]);
}

#[test]
fn an_error_after_being_asked_to_stop_undoes_nothing() {
    for trigger in all_triggers() {
        let mut sequence = powering_off(trigger);
        assert_eq!(sequence.step(Input::Stop, ms(1025)), []);
        assert!(!sequence.is_going_down(), "not known yet");
        let error = Input::PowerOff(Err("terminated".to_owned()));
        assert_eq!(sequence.step(error, ms(1030)), []);
        assert!(sequence.is_going_down());
        assert_eq!(sequence.step(Input::Tick, ms(500_000)), []);
    }
}

#[test]
fn what_arrives_during_the_pause_waits_for_it_and_undoes_it() {
    for (input, why) in [
        (Input::KeepAwake, "the gateway asked to stay on"),
        (Input::LlamaSwap(Some(1)), "a request arrived"),
        (Input::Stop, "the agent is stopping"),
    ] {
        let mut sequence = pausing(Trigger::Idle);
        assert_eq!(sequence.step(input.clone(), ms(1015)), []);
        // Resuming before the pause has been answered could lose the race.
        assert_eq!(
            sequence.step(Input::Paused(PauseOutcome::Paused), ms(1020)),
            [Action::Resume]
        );
        assert_eq!(
            sequence.step(Input::Resumed, ms(1030)),
            cancelled(why, None)
        );

        let mut sequence = pausing(Trigger::Idle);
        assert_eq!(sequence.step(input, ms(1015)), []);
        assert_eq!(
            sequence.step(Input::Paused(PauseOutcome::Busy(1)), ms(1020)),
            cancelled(why, None),
            "never paused: nothing to resume"
        );
    }
}

#[test]
fn a_failed_power_off_resumes_and_cancels() {
    for trigger in all_triggers() {
        let id = matches!(trigger, Trigger::Command { .. }).then_some("c1");
        let mut sequence = powering_off(trigger);
        assert_eq!(
            sequence.step(Input::PowerOff(Err("refused".to_owned())), ms(1030)),
            [Action::Resume]
        );
        // The gateway hears of it when llama-swap serves again, not before.
        assert!(sequence.reason().is_some());
        assert_eq!(
            sequence.step(Input::Resumed, ms(1040)),
            cancelled("the power-off failed: refused", id)
        );
        assert_eq!(sequence.reason(), None);
    }
}

#[test]
fn a_machine_that_stays_up_cancels_after_the_grace_time() {
    let mut sequence = powering_off(command(false));
    sequence.step(Input::PowerOff(Ok(())), ms(2000));
    assert_eq!(sequence.step(Input::Tick, ms(121_999)), []);
    assert_eq!(sequence.step(Input::Tick, ms(122_000)), [Action::Resume]);
    assert!(!sequence.is_going_down());
    // The command was already reported as succeeded.
    assert_eq!(
        sequence.step(Input::Resumed, ms(122_010)),
        cancelled("the machine is still up 120 s after the power-off", None)
    );
}

#[test]
fn after_power_off_nothing_stops_it() {
    let mut sequence = powering_off(Trigger::Idle);
    for input in [Input::KeepAwake, Input::LlamaSwap(Some(1)), Input::Stop] {
        assert_eq!(sequence.step(input, ms(1025)), []);
    }
    sequence.step(Input::PowerOff(Ok(())), ms(1030));
    for input in [
        Input::KeepAwake,
        Input::LlamaSwap(Some(1)),
        Input::LinkLost,
        Input::Stop,
    ] {
        assert_eq!(sequence.step(input, ms(1040)), []);
        assert!(sequence.is_going_down());
    }
}

#[test]
fn stopping_the_agent_before_power_off_cancels() {
    for trigger in all_triggers() {
        for stage in [started, settling, checking] {
            let id = matches!(trigger, Trigger::Command { .. }).then_some("c1");
            let mut sequence = stage(trigger.clone());
            assert_eq!(
                sequence.step(Input::Stop, ms(1000)),
                cancelled("the agent is stopping", id)
            );
        }
    }
}

#[test]
fn a_second_start_changes_nothing() {
    let mut sequence = settling(Trigger::Idle);
    let again = sequence.start(command(true), "other".to_owned(), true);
    assert_eq!(again, []);
    assert_eq!(sequence.reason(), Some("why"));
    // Still an idle one: a request stops it.
    assert_eq!(
        sequence.step(Input::LlamaSwap(Some(1)), ms(20)),
        cancelled("a request arrived", None)
    );
}

#[test]
fn it_can_start_again_after_a_cancellation() {
    let mut sequence = settling(Trigger::Idle);
    sequence.step(Input::KeepAwake, ms(10));
    let again = sequence.start(Trigger::Idle, "why".to_owned(), true);
    assert_eq!(again, announce());
}

/// What the outside world owes the sequence, and what it has seen so far.
#[derive(Clone, Default)]
struct World {
    owed: Vec<Action>,
    now: i64,
    announced: bool,
    /// The count of the last answer to `Check`.
    fresh: Option<Option<u32>>,
    wakeable: bool,
    paused: bool,
    /// The pause may have gone through without an answer.
    maybe_paused: bool,
    refused: bool,
    off: bool,
    /// `power_off` was asked for, and nobody has given it up since.
    powering_off: bool,
    /// The agent was asked to stop after that: the machine is going down,
    /// whatever `power_off` says.
    leaving: bool,
    /// llama-swap is being resumed, or has been.
    gave_up: bool,
    /// Something that must stop the sequence was seen before `power_off`.
    objection: bool,
    /// A count was read that says what the trigger gives way to: anything for
    /// an orphan, a request for a node that is not used.
    counted: bool,
    ended: bool,
}

/// Follows every order of answers and events, `depth` steps deep, and checks
/// at each step what must never happen.
fn explore(sequence: Sequence, world: World, trigger: &Trigger, depth: u32, visited: &mut u64) {
    *visited += 1;
    if depth == 0 || world.ended {
        return;
    }
    let force = *trigger == command(true);
    // Nothing but somebody who needs the node may keep it on.
    let must_go_off = matches!(trigger, Trigger::Orphan | Trigger::Unseen);
    let mut choices: Vec<(Input, World)> = Vec::new();

    // Answers to what was asked.
    for (index, action) in world.owed.iter().enumerate() {
        let mut next = world.clone();
        next.owed.remove(index);
        match action {
            Action::Announce { .. } => {
                next.announced = true;
                choices.push((Input::Announced, next));
            }
            Action::Check => {
                for in_flight in [None, Some(0), Some(1)] {
                    for wake_on_lan in [None, Some(true), Some(false)] {
                        let mut next = next.clone();
                        next.fresh = Some(in_flight);
                        next.counted |= gives_way(trigger, in_flight);
                        next.wakeable = wake_on_lan != Some(false);
                        let input = Input::Checked {
                            in_flight,
                            wake_on_lan,
                        };
                        choices.push((input, next));
                    }
                }
            }
            Action::Pause(pause_if) => {
                let mut paused = next.clone();
                paused.paused = true;
                choices.push((Input::Paused(PauseOutcome::Paused), paused));
                let mut failed = next.clone();
                failed.maybe_paused = true;
                let outcome = PauseOutcome::Failed("x".to_owned());
                choices.push((Input::Paused(outcome), failed));
                let mut refused = next.clone();
                refused.refused = true;
                refused.maybe_paused = true;
                let outcome = PauseOutcome::Refused("x".to_owned());
                choices.push((Input::Paused(outcome), refused));
                if *pause_if != PauseIf::Always {
                    let mut busy = next.clone();
                    busy.counted = true;
                    choices.push((Input::Paused(PauseOutcome::Busy(1)), busy));
                }
                if *pause_if == PauseIf::Idle {
                    choices.push((Input::Paused(PauseOutcome::Unknown), next));
                }
            }
            Action::PowerOff => {
                let mut off = next.clone();
                off.off = true;
                choices.push((Input::PowerOff(Ok(())), off));
                choices.push((Input::PowerOff(Err("x".to_owned())), next));
            }
            Action::Resume => {
                next.paused = false;
                next.maybe_paused = false;
                choices.push((Input::Resumed, next));
            }
            Action::Done { .. } | Action::Cancelled { .. } => {}
        }
    }
    // Things that happen by themselves.
    for input in [
        Input::LinkLost,
        Input::KeepAwake,
        Input::LlamaSwap(None),
        Input::LlamaSwap(Some(0)),
        Input::LlamaSwap(Some(1)),
        Input::Stop,
    ] {
        let mut next = world.clone();
        let stops = match (&input, trigger) {
            (Input::Stop, _) => true,
            (Input::KeepAwake | Input::LlamaSwap(Some(1)), _) => !force,
            (Input::LlamaSwap(Some(_)), Trigger::Orphan) => true,
            _ => false,
        };
        next.objection |= stops && !next.powering_off;
        if let Input::LlamaSwap(in_flight) = input {
            next.counted |= gives_way(trigger, in_flight);
        }
        next.leaving |= input == Input::Stop && next.powering_off;
        choices.push((input, next));
    }
    let mut later = world.clone();
    later.now += 200_000;
    choices.push((Input::Tick, later));

    for (input, mut next) in choices {
        let mut sequence = sequence.clone();
        let actions = sequence.step(input.clone(), ms(next.now));
        for action in &actions {
            // Given up before `power_off` was called.
            if must_go_off
                && !next.powering_off
                && !next.gave_up
                && matches!(action, Action::Resume | Action::Cancelled { .. })
            {
                assert!(
                    next.counted || next.objection || !next.wakeable,
                    "{trigger:?}: {action:?} after {input:?}, although nobody needs the node"
                );
            }
            assert!(
                !next.leaving || matches!(action, Action::Done { .. }),
                "{action:?} after {input:?}, with the machine going down"
            );
            match action {
                Action::Pause(_) => {
                    assert!(next.wakeable, "paused a node that cannot be woken");
                    assert!(
                        force
                            || next.fresh == Some(Some(0)) && *trigger != Trigger::Orphan
                            || next.fresh == Some(None) && must_go_off,
                        "{trigger:?} paused with {:?} in flight",
                        next.fresh
                    );
                }
                Action::PowerOff => {
                    next.powering_off = true;
                    assert!(next.wakeable);
                    assert!(!next.objection, "{trigger:?} went on after {input:?}");
                    assert!(
                        next.paused || next.maybe_paused,
                        "power-off without trying to pause"
                    );
                    assert!(
                        next.paused || next.refused || force || must_go_off,
                        "power-off although the pause failed"
                    );
                }
                Action::Resume => {
                    next.powering_off = false;
                    next.gave_up = true;
                }
                Action::Done { .. } => assert!(next.off),
                Action::Cancelled { .. } => {
                    assert!(
                        !next.paused && !next.maybe_paused,
                        "cancelled with llama-swap still paused, after {input:?}"
                    );
                    next.ended = true;
                }
                _ => {}
            }
        }
        assert_eq!(sequence.reason().is_none(), next.ended);
        // Whatever is not over is waiting for an answer or for the time.
        next.owed.extend(
            actions
                .into_iter()
                .filter(|action| !matches!(action, Action::Done { .. } | Action::Cancelled { .. })),
        );
        let is_over = next.ended || next.gave_up || next.powering_off;
        if must_go_off && !is_over && !next.counted && !next.objection {
            goes_off(&sequence, &next, trigger);
        }
        if !next.ended && !next.leaving && next.owed.is_empty() {
            let mut probe = sequence.clone();
            let actions = probe.step(Input::Tick, ms(next.now + 200_000));
            assert!(!actions.is_empty(), "stuck after {input:?}");
        }
        explore(sequence, next, trigger, depth - 1, visited);
    }
}

/// Whether an orphan node, or one that is not used, stays on for this count.
fn gives_way(trigger: &Trigger, in_flight: Option<u32>) -> bool {
    match trigger {
        Trigger::Orphan => in_flight.is_some(),
        _ => in_flight.is_some_and(|count| count > 0),
    }
}

/// From here on everything is answered and nobody needs the node: whatever the
/// check and the pause say, `power_off` must be called.
fn goes_off(sequence: &Sequence, world: &World, trigger: &Trigger) {
    let counts = [None, Some(0)].into_iter();
    for count in counts.filter(|count| !gives_way(trigger, *count)) {
        for outcome in [
            PauseOutcome::Paused,
            PauseOutcome::Refused("x".to_owned()),
            PauseOutcome::Failed("x".to_owned()),
        ] {
            let (mut sequence, mut owed) = (sequence.clone(), world.owed.clone());
            let mut now = world.now;
            // One for each phase, and an answer that comes too late.
            for _ in 0..5 {
                if owed == [Action::PowerOff] {
                    break;
                }
                let input = match owed.pop() {
                    Some(Action::Announce { .. }) => Input::Announced,
                    Some(Action::Check) => checked(count),
                    Some(Action::Pause(_)) => Input::Paused(outcome.clone()),
                    Some(other) => panic!("{trigger:?}: {other:?}, although nobody needs the node"),
                    None => {
                        now += 200_000;
                        Input::Tick
                    }
                };
                owed = sequence.step(input, ms(now));
            }
            assert_eq!(owed, [Action::PowerOff], "after {count:?} and {outcome:?}");
        }
    }
}

#[test]
fn no_order_of_events_powers_off_wrongly_or_gets_stuck() {
    let mut visited = 0;
    for trigger in all_triggers() {
        for linked in [true, false] {
            let mut sequence = Sequence::new(SETTLE, GRACE);
            let owed = sequence.start(trigger.clone(), "why".to_owned(), linked);
            assert_eq!(owed.len(), 1);
            let world = World {
                owed,
                wakeable: true,
                ..World::default()
            };
            explore(sequence, world, &trigger, 6, &mut visited);
        }
    }
    assert!(visited > 100_000, "{visited} states");
}
