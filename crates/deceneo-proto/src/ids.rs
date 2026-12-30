//! Validated identifiers.
//!
//! Every identifier is checked when it is built and when it is deserialized,
//! so a value of these types is always safe to use as a file name, a log
//! field or an URL path segment.

use std::fmt;

use serde::{Deserialize, Deserializer, Serialize, Serializer};

/// Why a string is not a valid identifier. The message names the kind of
/// identifier and the rule that was broken, never the offending input.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdError {
    #[error("{kind} must not be empty")]
    Empty { kind: &'static str },
    #[error("{kind} is longer than {max} characters")]
    TooLong { kind: &'static str, max: usize },
    #[error("{kind} must start with a lowercase letter or a digit")]
    BadStart { kind: &'static str },
    #[error("{kind} contains the character {ch:?}, which is not allowed")]
    BadChar { kind: &'static str, ch: char },
}

/// A first character in `[a-z0-9]`, then up to `max_len - 1` characters from
/// `[a-z0-9]` plus `extra`.
fn validate(kind: &'static str, max_len: usize, extra: &[char], s: &str) -> Result<(), IdError> {
    if s.is_empty() {
        return Err(IdError::Empty { kind });
    }
    // Valid identifiers are ASCII, so bytes and characters coincide.
    if s.len() > max_len {
        return Err(IdError::TooLong { kind, max: max_len });
    }
    for (index, ch) in s.chars().enumerate() {
        let alphanumeric = ch.is_ascii_lowercase() || ch.is_ascii_digit();
        if index == 0 {
            if !alphanumeric {
                return Err(IdError::BadStart { kind });
            }
        } else if !alphanumeric && !extra.contains(&ch) {
            return Err(IdError::BadChar { kind, ch });
        }
    }
    Ok(())
}

macro_rules! id_type {
    ($(#[$doc:meta])* $name:ident, kind: $kind:literal, max_len: $max_len:literal, extra: $extra:expr) => {
        $(#[$doc])*
        #[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
        pub struct $name(String);

        impl $name {
            /// Builds an identifier, or says why the string is not one.
            pub fn new(value: impl Into<String>) -> Result<Self, IdError> {
                let value = value.into();
                validate($kind, $max_len, &$extra, &value)?;
                Ok(Self(value))
            }

            pub fn as_str(&self) -> &str {
                &self.0
            }
        }

        impl fmt::Display for $name {
            fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
                f.write_str(&self.0)
            }
        }

        impl Serialize for $name {
            fn serialize<S: Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
                serializer.serialize_str(&self.0)
            }
        }

        impl<'de> Deserialize<'de> for $name {
            fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
                let value = String::deserialize(deserializer)?;
                Self::new(value).map_err(serde::de::Error::custom)
            }
        }
    };
}

id_type! {
    /// Identifies a node: `^[a-z0-9][a-z0-9-]{0,31}$`.
    NodeId, kind: "node id", max_len: 32, extra: ['-']
}

id_type! {
    /// Identifies a model: `^[a-z0-9][a-z0-9._-]{0,63}$`.
    ModelId, kind: "model id", max_len: 64, extra: ['.', '_', '-']
}

id_type! {
    /// Identifies an API client: same shape as [`NodeId`].
    ClientId, kind: "client id", max_len: 32, extra: ['-']
}
