//! Keeps a repeated event from flooding the log.

use std::sync::atomic::{AtomicU64, Ordering};

/// Counts an event that several tasks can cause.
#[derive(Debug, Default)]
pub(crate) struct Counter(AtomicU64);

impl Counter {
    /// The number of this event, from 1.
    pub(crate) fn next(&self) -> u64 {
        self.0.fetch_add(1, Ordering::Relaxed) + 1
    }

    pub(crate) fn count(&self) -> u64 {
        self.0.load(Ordering::Relaxed)
    }
}

/// True for 1, 10, 100, ...: when a repeated event is worth a log line.
pub(crate) fn is_round(count: u64) -> bool {
    let mut rest = count;
    while rest >= 10 && rest.is_multiple_of(10) {
        rest /= 10;
    }
    rest == 1
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn round_counts() {
        let round: Vec<u64> = (1..=1000).filter(|n| is_round(*n)).collect();
        assert_eq!(round, [1, 10, 100, 1000]);
        assert!(!is_round(0));
    }
}
