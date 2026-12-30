#![allow(clippy::unwrap_used, clippy::expect_used)]

//! When the node counts as idle. Time is a number: nothing here waits.

use std::sync::Arc;
use std::time::Duration;

use deceneo_agent::clock::{Clocks, MonotonicClock};
use deceneo_agent::idle::{IdleTracker, Verdict};
use deceneo_agent::shutdown::Trigger;
use deceneo_proto::{Clock, InferenceState, ManualClock, UnixMs};

const IDLE: Duration = Duration::from_secs(900);
const ORPHAN: Duration = Duration::from_secs(1800);

fn at(seconds: i64) -> UnixMs {
    UnixMs(seconds * 1000)
}

fn serving(in_flight: u32) -> InferenceState {
    InferenceState {
        ready: true,
        models: Vec::new(),
        in_flight,
    }
}

/// A tracker that has known since second 0 that nothing is running.
fn quiet() -> IdleTracker {
    let mut tracker = IdleTracker::new(IDLE, ORPHAN, at(0));
    tracker.inference(Some(&serving(0)), at(0));
    tracker
}

fn trigger(tracker: &IdleTracker, now: UnixMs) -> Option<Trigger> {
    match tracker.verdict(now) {
        Verdict::PowerOff { trigger, .. } => Some(trigger),
        _ => None,
    }
}

fn powers_off(tracker: &IdleTracker, now: UnixMs) -> bool {
    matches!(tracker.verdict(now), Verdict::PowerOff { .. })
}

#[test]
fn idle_after_timeout() {
    let tracker = quiet();
    assert_eq!(
        tracker.verdict(at(899)),
        Verdict::IdleFor(Duration::from_secs(899))
    );
    let Verdict::PowerOff { reason, .. } = tracker.verdict(at(900)) else {
        panic!("still on");
    };
    assert_eq!(reason, "no requests for 900 s");
}

#[test]
fn in_flight_resets_timer() {
    let mut tracker = quiet();
    tracker.inference(Some(&serving(1)), at(800));
    assert_eq!(tracker.verdict(at(5000)), Verdict::Busy);
    // The period starts when the last request ends, not when it arrived.
    tracker.inference(Some(&serving(0)), at(5000));
    assert_eq!(
        tracker.verdict(at(5899)),
        Verdict::IdleFor(Duration::from_secs(899))
    );
    assert!(powers_off(&tracker, at(5900)));
}

#[test]
fn an_unchanged_report_does_not_reset_the_timer() {
    let mut tracker = quiet();
    // A model was unloaded, say: still nothing in flight.
    tracker.inference(Some(&serving(0)), at(800));
    assert!(powers_off(&tracker, at(900)));
}

#[test]
fn keep_awake_blocks_until_expiry() {
    let mut tracker = quiet();
    tracker.keep_awake("copy".to_owned(), at(2000));
    assert_eq!(tracker.verdict(at(1999)), Verdict::Busy);
    // Nobody has to take it back.
    assert!(powers_off(&tracker, at(2000)));
}

#[test]
fn the_last_keep_awake_counts_longer_or_shorter() {
    let mut tracker = quiet();
    tracker.keep_awake("hours".to_owned(), at(3000));
    tracker.keep_awake("days".to_owned(), at(9000));
    assert_eq!(tracker.kept_awake_by(at(3000)), Some("days"));
    tracker.keep_awake("minutes".to_owned(), at(4000));
    assert_eq!(tracker.kept_awake_by(at(3999)), Some("minutes"));
    assert_eq!(tracker.verdict(at(3999)), Verdict::Busy);
    assert!(powers_off(&tracker, at(4000)));
}

/// As if it had been asked for until then.
#[test]
fn a_keep_awake_taken_back_is_like_one_that_is_over() {
    for taken_back in [false, true] {
        let mut tracker = quiet();
        let end = if taken_back { 9000 } else { 5000 };
        tracker.keep_awake("a job".to_owned(), at(end));
        tracker.inference(None, at(4800));
        assert_eq!(tracker.end_keep_awake(at(5000)), taken_back);
        assert!(!tracker.end_keep_awake(at(5001)), "there is none any more");
        assert!(!powers_off(&tracker, at(4800 + 1799)));
        assert_eq!(trigger(&tracker, at(4800 + 1800)), Some(Trigger::Orphan));
        // Nor is the long period any different.
        tracker.inference(Some(&serving(0)), at(5000 + 2600));
        assert!(!powers_off(&tracker, at(5000 + 2699)));
        assert_eq!(trigger(&tracker, at(5000 + 2700)), Some(Trigger::Unseen));
    }
}

#[test]
fn operation_blocks() {
    let mut tracker = quiet();
    tracker.operation(true);
    assert_eq!(tracker.verdict(at(10_000)), Verdict::Busy);
    tracker.operation(false);
    assert!(powers_off(&tracker, at(10_000)));
}

#[test]
fn wake_on_lan_off_blocks_power_off() {
    let mut tracker = quiet();
    tracker.wake_on_lan(Some(false));
    assert_eq!(
        tracker.verdict(at(100_000)),
        Verdict::IdleFor(Duration::from_secs(100_000))
    );
    // Not even when llama-swap is gone.
    tracker.inference(None, at(100_000));
    assert!(!powers_off(&tracker, at(200_000)));

    // Unreadable is not off.
    tracker.wake_on_lan(None);
    assert!(powers_off(&tracker, at(200_000)));
    tracker.wake_on_lan(Some(true));
    assert!(powers_off(&tracker, at(200_000)));
}

#[test]
fn unresponsive_llama_swap_uses_orphan_timeout() {
    let mut tracker = IdleTracker::new(IDLE, ORPHAN, at(0));
    tracker.inference(None, at(0));
    assert!(!powers_off(&tracker, at(900)));
    assert!(!powers_off(&tracker, at(1799)));
    let Verdict::PowerOff { reason, .. } = tracker.verdict(at(1800)) else {
        panic!("still on");
    };
    assert_eq!(reason, "llama-swap has not answered for 1800 s");
}

#[test]
fn nothing_heard_yet_counts_as_unanswered() {
    let tracker = IdleTracker::new(IDLE, ORPHAN, at(0));
    assert!(!powers_off(&tracker, at(900)));
    assert!(powers_off(&tracker, at(1800)));
}

#[test]
fn losing_llama_swap_starts_the_orphan_period_and_finding_it_the_idle_one() {
    let mut tracker = quiet();
    // It was serving when it stopped answering: that request is unknown now.
    tracker.inference(Some(&serving(1)), at(800));
    tracker.inference(None, at(850));
    // Repeating it does not start the period again.
    tracker.inference(None, at(1000));
    assert!(!powers_off(&tracker, at(850 + 1799)));
    assert!(powers_off(&tracker, at(850 + 1800)));

    tracker.inference(Some(&serving(0)), at(2000));
    assert!(!powers_off(&tracker, at(2899)));
    assert!(powers_off(&tracker, at(2900)));
}

#[test]
fn a_llama_swap_that_comes_and_goes_does_not_keep_the_node_on() {
    let mut tracker = quiet();
    // Every 100 s it changes its mind: neither period ever runs out.
    for step in 1..27 {
        let state = serving(0);
        tracker.inference((step % 2 == 0).then_some(&state), at(step * 100));
        assert!(!powers_off(&tracker, at(step * 100)), "at step {step}");
    }
    // No request seen for 900 + 1800 s.
    assert!(!powers_off(&tracker, at(2699)));
    assert_eq!(trigger(&tracker, at(2700)), Some(Trigger::Unseen));
}

#[test]
fn a_cancelled_shutdown_starts_from_zero() {
    let mut tracker = quiet();
    assert!(powers_off(&tracker, at(900)));
    tracker.restart(at(910));
    assert!(!powers_off(&tracker, at(1809)));
    assert!(powers_off(&tracker, at(1810)));

    // The orphan period too.
    let mut tracker = IdleTracker::new(IDLE, ORPHAN, at(0));
    tracker.restart(at(100));
    assert!(!powers_off(&tracker, at(1899)));
    assert_eq!(trigger(&tracker, at(1900)), Some(Trigger::Orphan));
}

#[test]
fn attempts_that_are_given_up_do_not_keep_an_unused_node_on() {
    let mut tracker = quiet();
    // What goes wrong each time has nothing to do with a request.
    for attempt in [900, 1800] {
        assert!(!powers_off(&tracker, at(attempt - 1)));
        assert_eq!(trigger(&tracker, at(attempt)), Some(Trigger::Idle));
        tracker.restart(at(attempt));
    }
    // No request seen for 900 + 1800 s: that is another matter.
    assert!(!powers_off(&tracker, at(2699)));
    assert_eq!(trigger(&tracker, at(2700)), Some(Trigger::Unseen));
    // Nor does it try all the time, if that fails too.
    tracker.restart(at(2700));
    assert!(!powers_off(&tracker, at(3599)));
    assert_eq!(trigger(&tracker, at(3600)), Some(Trigger::Unseen));
    // The same if llama-swap is silent by now, or comes and goes.
    tracker.restart(at(3600));
    tracker.inference(None, at(3700));
    assert!(!powers_off(&tracker, at(4499)));
    assert_eq!(trigger(&tracker, at(4500)), Some(Trigger::Unseen));
}

#[test]
fn an_attempt_given_up_for_somebody_who_needs_the_node_counts_for_nothing() {
    // A request.
    let mut tracker = quiet();
    tracker.restart(at(900));
    tracker.inference(Some(&serving(1)), at(1000));
    tracker.inference(Some(&serving(0)), at(5000));
    assert_eq!(trigger(&tracker, at(5900)), Some(Trigger::Idle));
    assert_eq!(trigger(&tracker, at(9000)), Some(Trigger::Idle));

    // A `keep_awake`, and a command under way.
    let mut tracker = quiet();
    tracker.keep_awake("a job".to_owned(), at(9000));
    tracker.restart(at(900));
    assert_eq!(tracker.verdict(at(8999)), Verdict::Busy);
    assert_eq!(trigger(&tracker, at(9000)), Some(Trigger::Idle));
    let mut tracker = quiet();
    tracker.operation(true);
    tracker.restart(at(900));
    tracker.operation(false);
    assert_eq!(trigger(&tracker, at(9000)), Some(Trigger::Idle));
}

#[test]
fn the_long_period_counts_from_the_end_of_a_keep_awake() {
    // The count is lost shortly before the end: that alone is no reason to go
    // off as soon as it is over.
    let mut tracker = quiet();
    tracker.keep_awake("a job".to_owned(), at(5000));
    tracker.inference(None, at(4800));
    assert_eq!(tracker.verdict(at(4999)), Verdict::Busy);
    assert!(!powers_off(&tracker, at(5000)));
    assert!(!powers_off(&tracker, at(4800 + 1799)));
    assert_eq!(trigger(&tracker, at(4800 + 1800)), Some(Trigger::Orphan));

    // And if it comes and goes, the whole long period has to pass.
    let mut tracker = quiet();
    tracker.keep_awake("a job".to_owned(), at(5000));
    for step in 48..77 {
        let state = serving(0);
        tracker.inference((step % 2 == 1).then_some(&state), at(step * 100));
        assert!(!powers_off(&tracker, at(step * 100)), "at step {step}");
    }
    assert!(!powers_off(&tracker, at(5000 + 2699)));
    assert_eq!(trigger(&tracker, at(5000 + 2700)), Some(Trigger::Unseen));
}

#[test]
fn attempts_given_up_before_a_keep_awake_count_for_nothing_after_it() {
    let mut tracker = quiet();
    tracker.restart(at(900));
    tracker.keep_awake("a job".to_owned(), at(5000));
    // The usual way is tried again first.
    assert_eq!(trigger(&tracker, at(5000)), Some(Trigger::Idle));
    assert_eq!(trigger(&tracker, at(9000)), Some(Trigger::Idle));
}

#[test]
fn an_orphan_timeout_shorter_than_the_idle_one_ends_too() {
    // llama-swap answers only while the node is being powered off, so every
    // attempt is given up.
    let mut tracker = IdleTracker::new(ORPHAN, IDLE, at(0));
    for attempt in [900, 1800] {
        assert!(!powers_off(&tracker, at(attempt - 1)));
        assert_eq!(trigger(&tracker, at(attempt)), Some(Trigger::Orphan));
        tracker.inference(Some(&serving(0)), at(attempt));
        tracker.restart(at(attempt));
        tracker.inference(None, at(attempt));
    }
    assert!(!powers_off(&tracker, at(2699)));
    assert_eq!(trigger(&tracker, at(2700)), Some(Trigger::Unseen));
    // Not all the time, if that fails too.
    tracker.restart(at(2700));
    assert!(!powers_off(&tracker, at(3599)));
    assert_eq!(trigger(&tracker, at(3600)), Some(Trigger::Unseen));
}

#[test]
fn new_timeouts_apply_to_the_period_that_is_running() {
    let mut tracker = quiet();
    tracker.set_timeouts(Duration::from_secs(60), Duration::from_secs(120));
    assert!(powers_off(&tracker, at(60)));
    tracker.inference(None, at(60));
    assert!(!powers_off(&tracker, at(179)));
    assert!(powers_off(&tracker, at(180)));
}

/// R1: the tracker lives on the monotonic clock, so the wall clock can jump by
/// hours in both directions and the verdict does not change.
#[test]
fn a_jump_of_the_wall_clock_changes_nothing() {
    let wall = Arc::new(ManualClock::new(at(1_800_000_000)));
    let monotonic = Arc::new(ManualClock::new(UnixMs(0)));
    let clocks = Clocks {
        wall: wall.clone(),
        monotonic: monotonic.clone(),
    };
    let mut tracker = IdleTracker::new(IDLE, ORPHAN, clocks.monotonic.now());
    tracker.inference(Some(&serving(0)), clocks.monotonic.now());

    monotonic.advance(Duration::from_secs(10));
    wall.set(at(1_800_000_000 + 7 * 3600));
    assert!(!powers_off(&tracker, clocks.monotonic.now()));
    monotonic.advance(Duration::from_secs(889));
    wall.set(at(1_800_000_000 - 7 * 3600));
    assert!(!powers_off(&tracker, clocks.monotonic.now()));
    monotonic.advance(Duration::from_secs(1));
    assert!(powers_off(&tracker, clocks.monotonic.now()));
}

#[test]
fn the_monotonic_clock_moves_forward_from_zero() {
    let clock = MonotonicClock::new();
    let first = clock.now();
    assert!((0..60_000).contains(&first.0));
    std::thread::sleep(Duration::from_millis(5));
    assert!(clock.now() > first);
}
