//! Who guesses at the password has to wait.
//!
//! - **One address** may be wrong [`FREE`] times. The last of these, and each
//!   one after it, makes the address wait: 1 minute, then twice as long each
//!   time, up to 15 minutes. While it waits it is not even listened to, and that
//!   does not make it wait longer. The right password, or a day without a wrong
//!   one, wipes the slate clean.
//! - **All together** may be wrong [`ALL_FREE`] times in a row, and then once
//!   every [`ALL_PAUSE`]. This is for somebody with many addresses, and while it
//!   lasts nobody new can count on getting in. How long depends on how many they
//!   are. An address that goes on guessing is soon down to one attempt in 15
//!   minutes: all those of a network of 254 use up this pace for about 20
//!   minutes, and then leave most of it free. From about 900 addresses on it
//!   never ends. Who has signed in already stays in, whatever happens here.
//!
//! An attempt counts as wrong from its beginning, until it turns out to be
//! right: a hundred at the same time are not a hundred free ones.
//!
//! An address of IPv6 counts by its first 64 bits, because a machine can use all
//! those that share them. The price: a house is normally one such network, and
//! there who guesses makes everybody wait.
//!
//! There is no more than [`MAX_ADDRESSES`] in memory. When they are too many the
//! one that has least to wait is forgotten.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv6Addr};
use std::time::{Duration, Instant};

const FREE: u32 = 5;
const FIRST_WAIT: Duration = Duration::from_secs(60);
const LONGEST_WAIT: Duration = Duration::from_secs(15 * 60);
const FORGOTTEN_AFTER: Duration = Duration::from_secs(24 * 60 * 60);
const MAX_ADDRESSES: usize = 1024;
const ALL_FREE: u32 = 20;
const ALL_PAUSE: Duration = Duration::from_secs(1);

/// Why an attempt is not listened to, and for how long.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Wait {
    /// This address has been wrong too many times.
    Address(Duration),
    /// All of them together have.
    Everybody(Duration),
}

#[derive(Debug, Default)]
pub(crate) struct Guesses {
    addresses: HashMap<IpAddr, Wrong>,
    /// When all the wrong attempts together are forgotten: each one moves it
    /// further by [`ALL_PAUSE`].
    all_until: Option<Instant>,
}

#[derive(Debug, Clone, Copy)]
struct Wrong {
    times: u32,
    last: Instant,
    /// It waits until then.
    until: Instant,
}

/// The address that counts: the network, for IPv6. One of IPv4 stays itself also
/// when it is written as one of IPv6.
pub(crate) fn network_of(address: IpAddr) -> IpAddr {
    match address.to_canonical() {
        IpAddr::V6(address) => {
            let host = u128::from(u64::MAX);
            Ipv6Addr::from_bits(address.to_bits() & !host).into()
        }
        address => address,
    }
}

impl Guesses {
    /// Whether this address may try now.
    pub(crate) fn check(&self, address: IpAddr, now: Instant) -> Result<(), Wait> {
        if let Some(wrong) = self.addresses.get(&network_of(address)) {
            let wait = wrong.until.saturating_duration_since(now);
            if !wait.is_zero() {
                return Err(Wait::Address(wait));
            }
        }
        let all = self.all_until.unwrap_or(now);
        let over =
            (all.saturating_duration_since(now) + ALL_PAUSE).saturating_sub(ALL_FREE * ALL_PAUSE);
        if over.is_zero() {
            Ok(())
        } else {
            Err(Wait::Everybody(over))
        }
    }

    /// An attempt begins. Returns how long the address will have to wait if it is
    /// wrong, when it will.
    pub(crate) fn begin(
        &mut self,
        address: IpAddr,
        now: Instant,
    ) -> Result<Option<Duration>, Wait> {
        self.check(address, now)?;
        let address = network_of(address);
        self.all_until = Some(self.all_until.map_or(now, |until| until.max(now)) + ALL_PAUSE);
        let is_remembered = |wrong: &Wrong| now.duration_since(wrong.last) < FORGOTTEN_AFTER;
        self.addresses.retain(|_, wrong| is_remembered(wrong));
        if self.addresses.len() >= MAX_ADDRESSES && !self.addresses.contains_key(&address) {
            let least = self
                .addresses
                .iter()
                .min_by_key(|(_, wrong)| (wrong.until.max(now), wrong.last))
                .map(|(address, _)| *address);
            if let Some(least) = least {
                self.addresses.remove(&least);
            }
        }
        let wrong = self.addresses.entry(address).or_insert(Wrong {
            times: 0,
            last: now,
            until: now,
        });
        wrong.times = wrong.times.saturating_add(1);
        wrong.last = now;
        let wait = wrong.times.checked_sub(FREE).map(|further| {
            let doubled = 2_u32.saturating_pow(further);
            FIRST_WAIT.saturating_mul(doubled).min(LONGEST_WAIT)
        });
        wrong.until = now + wait.unwrap_or_default();
        Ok(wait)
    }

    /// The attempt was right.
    pub(crate) fn forgive(&mut self, address: IpAddr) {
        self.addresses.remove(&network_of(address));
        self.all_until = self
            .all_until
            .and_then(|until| until.checked_sub(ALL_PAUSE));
    }
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    const MINUTE: Duration = Duration::from_secs(60);

    fn ip(text: &str) -> IpAddr {
        text.parse().unwrap()
    }

    /// The address number `n`, all different.
    fn address(n: u32) -> IpAddr {
        IpAddr::from((0x0a00_0000 + n).to_be_bytes())
    }

    #[test]
    fn an_address_waits_longer_and_longer() {
        let mut guesses = Guesses::default();
        let (one, other) = (ip("192.0.2.7"), ip("192.0.2.8"));
        let mut now = Instant::now();
        for _ in 0..4 {
            assert_eq!(guesses.begin(one, now), Ok(None));
        }
        for minutes in [1, 2, 4, 8, 15, 15, 15] {
            let wait = minutes * MINUTE;
            assert_eq!(guesses.begin(one, now), Ok(Some(wait)));
            assert_eq!(guesses.check(one, now), Err(Wait::Address(wait)));
            // To insist does not make it longer.
            for _ in 0..50 {
                assert_eq!(guesses.begin(one, now), Err(Wait::Address(wait)));
            }
            // It is nobody else's business.
            assert_eq!(guesses.check(other, now), Ok(()));
            let almost = now + wait - Duration::from_secs(1);
            let second = Duration::from_secs(1);
            assert_eq!(guesses.check(one, almost), Err(Wait::Address(second)));
            now += wait;
            assert_eq!(guesses.check(one, now), Ok(()));
        }
    }

    #[test]
    fn the_right_password_wipes_the_slate_clean() {
        let mut guesses = Guesses::default();
        let (one, now) = (ip("192.0.2.7"), Instant::now());
        for _ in 0..30 {
            for _ in 0..4 {
                assert_eq!(guesses.begin(one, now), Ok(None));
            }
            assert_eq!(guesses.begin(one, now), Ok(Some(MINUTE)));
            guesses.forgive(one);
            // The wrong ones before it still count for everybody together.
            guesses.all_until = None;
        }
        assert!(guesses.addresses.is_empty());
    }

    /// Whoever only ever types the right one never meets a limit.
    #[test]
    fn right_attempts_do_not_count_for_anybody() {
        let mut guesses = Guesses::default();
        let now = Instant::now();
        for n in 0..500 {
            assert_eq!(guesses.begin(address(n), now), Ok(None));
            guesses.forgive(address(n));
        }
    }

    #[test]
    fn a_day_later_nothing_is_remembered() {
        let mut guesses = Guesses::default();
        let (one, now) = (ip("192.0.2.7"), Instant::now());
        for _ in 0..5 {
            guesses.begin(one, now).unwrap();
        }
        let before = now + FORGOTTEN_AFTER - Duration::from_secs(1);
        assert_eq!(guesses.begin(one, before), Ok(Some(2 * MINUTE)));
        assert_eq!(guesses.begin(one, before + FORGOTTEN_AFTER), Ok(None));
    }

    /// Slower for all, and never for long.
    #[test]
    fn many_addresses_together_are_slowed_down() {
        let mut guesses = Guesses::default();
        let now = Instant::now();
        for n in 0..ALL_FREE {
            assert_eq!(guesses.begin(address(n), now), Ok(None));
        }
        let owner = ip("192.0.2.7");
        assert_eq!(guesses.check(owner, now), Err(Wait::Everybody(ALL_PAUSE)));
        // Refused ones do not add up.
        for n in 100..200 {
            let refused = Err(Wait::Everybody(ALL_PAUSE));
            assert_eq!(guesses.begin(address(n), now), refused);
        }
        let later = now + ALL_PAUSE;
        assert_eq!(guesses.begin(owner, later), Ok(None));
        assert_eq!(
            guesses.check(address(300), later),
            Err(Wait::Everybody(ALL_PAUSE))
        );
        // In the time it takes they are all forgotten.
        let later = later + ALL_FREE * ALL_PAUSE;
        for n in 400..400 + ALL_FREE {
            assert_eq!(guesses.begin(address(n), later), Ok(None));
        }
    }

    /// Every address of a home network guesses without a pause, for as long as it
    /// wants: the owner, who tries once a minute, gets in.
    #[test]
    fn a_whole_network_that_guesses_does_not_lock_the_owner_out() {
        let mut guesses = Guesses::default();
        let start = Instant::now();
        let owner = ip("192.0.2.7");
        let mut got_in = 0;
        for second in 0..4 * 60 * 60 {
            let now = start + Duration::from_secs(second);
            // They all come before the owner.
            for n in 0..253 {
                let _ = guesses.begin(address(n), now);
            }
            if second > 60 * 60 && second % 60 == 0 && guesses.begin(owner, now).is_ok() {
                guesses.forgive(owner);
                got_in += 1;
            }
        }
        assert!(got_in > 60, "{got_in} times in 3 hours");
    }

    #[test]
    fn the_memory_it_takes_has_a_limit() {
        let mut guesses = Guesses::default();
        let start = Instant::now();
        let locked = ip("192.0.2.7");
        for _ in 0..8 {
            let now = start;
            let _ = guesses.begin(locked, now);
        }
        for n in 0..3000 {
            let now = start + n * Duration::from_millis(10);
            guesses.all_until = None;
            assert_eq!(guesses.begin(address(n), now), Ok(None));
            assert!(guesses.addresses.len() <= MAX_ADDRESSES);
        }
        // Not the one that is waiting, as long as there are others.
        let now = start + Duration::from_secs(31);
        assert!(matches!(guesses.check(locked, now), Err(Wait::Address(_))));
    }

    #[test]
    fn addresses_count_by_who_can_use_them() {
        for (address, network) in [
            ("192.0.2.7", "192.0.2.7"),
            ("::ffff:192.0.2.7", "192.0.2.7"),
            ("2001:db8:1:2:3:4:5:6", "2001:db8:1:2::"),
            ("2001:db8:1:2:ffff::1", "2001:db8:1:2::"),
            ("2001:db8:1:3::1", "2001:db8:1:3::"),
            ("::1", "::"),
        ] {
            assert_eq!(network_of(ip(address)), ip(network), "{address}");
        }
    }
}
