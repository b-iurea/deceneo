//! Times: as a person writes them, and as a person reads them.

use std::str::FromStr;
use std::time::Duration;

use anyhow::Context;
use deceneo_proto::UnixMs;
use time::OffsetDateTime;
use time::format_description::well_known::Rfc3339;

/// A moment, or how far away it is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Until {
    At(UnixMs),
    In(Duration),
}

impl FromStr for Until {
    type Err = String;

    fn from_str(text: &str) -> Result<Self, String> {
        if let Ok(length) = length(text) {
            return Ok(Self::In(length));
        }
        let at = OffsetDateTime::parse(text, &Rfc3339).ok();
        at.and_then(|at| i64::try_from(at.unix_timestamp_nanos() / 1_000_000).ok())
            .map(|ms| Self::At(UnixMs(ms)))
            .ok_or_else(|| {
                "neither a length like 2h or 1h30m nor a time like 2027-01-31T18:00:00+01:00"
                    .to_owned()
            })
    }
}

impl Until {
    pub fn after(self, now: UnixMs) -> anyhow::Result<UnixMs> {
        match self {
            Self::At(at) => Ok(at),
            Self::In(length) => i64::try_from(length.as_millis())
                .ok()
                .and_then(|ms| now.0.checked_add(ms))
                .map(UnixMs)
                .context("too far away"),
        }
    }
}

/// Reads a length: `90s`, `45m`, `2h`, `1d`, or several from the longest unit
/// to the shortest, like `1h30m`. A number alone is refused: it could be
/// anything.
pub fn length(text: &str) -> Result<Duration, String> {
    const UNITS: [(char, u64); 4] = [('d', 86_400), ('h', 3_600), ('m', 60), ('s', 1)];
    let refused = || "a length is like 90s, 45m, 2h or 1h30m".to_owned();
    let mut rest = text;
    let mut units = UNITS.iter();
    let mut total: u64 = 0;
    while !rest.is_empty() {
        let digits = rest.len()
            - rest
                .trim_start_matches(|ch: char| ch.is_ascii_digit())
                .len();
        let (number, after) = rest.split_at(digits);
        let number: u64 = number.parse().map_err(|_| refused())?;
        let mut after = after.chars();
        let unit = after.next().ok_or_else(refused)?;
        let (_, seconds) = units.find(|(name, _)| *name == unit).ok_or_else(refused)?;
        total = number
            .checked_mul(*seconds)
            .and_then(|part| total.checked_add(part))
            .ok_or_else(refused)?;
        rest = after.as_str();
    }
    if total == 0 {
        return Err(refused());
    }
    Ok(Duration::from_secs(total))
}

/// In UTC, to the second.
pub fn text(at: UnixMs) -> String {
    OffsetDateTime::from_unix_timestamp(at.0.div_euclid(1000))
        .ok()
        .and_then(|at| at.format(&Rfc3339).ok())
        .unwrap_or_else(|| format!("{} ms", at.0))
}

#[cfg(test)]
#[allow(clippy::unwrap_used)]
mod tests {
    use super::*;

    #[test]
    fn lengths_need_their_unit() {
        for (text, seconds) in [
            ("90s", 90),
            ("45m", 2_700),
            ("2h", 7_200),
            ("1d", 86_400),
            ("1h30m", 5_400),
            ("1d2h3m4s", 93_784),
        ] {
            assert_eq!(length(text), Ok(Duration::from_secs(seconds)), "{text}");
        }
        for text in [
            "",
            "2",
            "h",
            "2 h",
            "-2h",
            "2H",
            "30m1h",
            "1h1h",
            "0s",
            "1.5h",
            "2w",
            "2hè",
            "99999999999999999999h",
            "9999999999999999999h",
        ] {
            assert!(length(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_time_needs_its_offset() {
        let at = |text: &str| text.parse::<Until>();
        let six = Until::At(UnixMs(1_800_000_000_000));
        assert_eq!(at("2027-01-15T08:00:00Z"), Ok(six));
        assert_eq!(at("2027-01-15T09:00:00+01:00"), Ok(six));
        assert_eq!(at("2h"), Ok(Until::In(Duration::from_secs(7_200))));
        for text in [
            "2027-01-15T08:00:00",
            "2027-01-15",
            "08:00",
            "tomorrow",
            "1800000000000",
        ] {
            assert!(at(text).is_err(), "{text}");
        }
    }

    #[test]
    fn a_length_starts_now() {
        let now = UnixMs(1_000);
        let after = |until: Until| until.after(now).ok();
        assert_eq!(
            after(Until::In(Duration::from_secs(2))),
            Some(UnixMs(3_000))
        );
        assert_eq!(after(Until::At(UnixMs(5))), Some(UnixMs(5)));
        assert_eq!(after(Until::In(Duration::from_secs(u64::MAX))), None);
    }

    #[test]
    fn times_are_shown_in_utc() {
        assert_eq!(text(UnixMs(1_800_000_000_999)), "2027-01-15T08:00:00Z");
        assert_eq!(text(UnixMs(-1)), "1969-12-31T23:59:59Z");
        assert_eq!(text(UnixMs(i64::MAX)), format!("{} ms", i64::MAX));
    }
}
