#![allow(clippy::unwrap_used, clippy::expect_used)]

use std::sync::Arc;
use std::time::Duration;

use deceneo_proto::{Clock, ManualClock, SystemClock, UnixMs};

fn assert_send_sync<T: Send + Sync>() {}

#[test]
fn manual_clock_only_moves_when_told() {
    let clock = ManualClock::new(UnixMs(1_000));
    assert_eq!(clock.now(), UnixMs(1_000));
    assert_eq!(clock.now(), UnixMs(1_000));

    clock.advance(Duration::from_millis(250));
    assert_eq!(clock.now(), UnixMs(1_250));

    clock.advance(Duration::from_secs(2));
    assert_eq!(clock.now(), UnixMs(3_250));

    clock.set(UnixMs(10));
    assert_eq!(clock.now(), UnixMs(10));
}

#[test]
fn manual_clock_advance_saturates() {
    let clock = ManualClock::new(UnixMs(i64::MAX - 5));
    clock.advance(Duration::from_secs(1));
    assert_eq!(clock.now(), UnixMs(i64::MAX));
}

#[test]
fn clocks_are_shareable_trait_objects() {
    assert_send_sync::<SystemClock>();
    assert_send_sync::<ManualClock>();

    let manual = Arc::new(ManualClock::new(UnixMs(0)));
    let shared: Arc<dyn Clock> = manual.clone();
    manual.advance(Duration::from_millis(7));
    assert_eq!(shared.now(), UnixMs(7));
}

#[test]
fn system_clock_reports_unix_milliseconds() {
    // 2023-11-14, comfortably in the past; the clock must be in milliseconds.
    let now = SystemClock.now();
    assert!(now > UnixMs(1_700_000_000_000), "{now:?}");
    assert!(SystemClock.now() >= now);
}

#[test]
fn unix_ms_is_a_bare_number_in_json() {
    assert_eq!(serde_json::to_string(&UnixMs(42)).unwrap(), "42");
    assert_eq!(serde_json::from_str::<UnixMs>("-5").unwrap(), UnixMs(-5));
}
