//! Secrets kept in files: private keys, the token of the control API, the
//! keys of llama-swap.

use std::fmt;
use std::fs::File;
use std::io::Read;
use std::path::{Path, PathBuf};

/// Text that must not end up in a log line or in an error.
#[derive(Clone, PartialEq, Eq)]
pub struct Secret(String);

impl Secret {
    pub fn new(text: impl Into<String>) -> Self {
        Self(text.into())
    }

    /// The text, for the one place that needs it.
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for Secret {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("Secret")
    }
}

/// Names the file, never what is in it.
#[derive(Debug, thiserror::Error)]
pub enum SecretError {
    #[error("cannot read {path}: {source}")]
    Read {
        path: PathBuf,
        source: std::io::Error,
    },
    #[error("{0} holds a secret and every user of this machine can use it: chmod o= {0}")]
    Exposed(PathBuf),
    #[error("{0} is empty, too large, or not text")]
    Unusable(PathBuf),
}

/// What `serde` says about a document it cannot use, without the value it did
/// not like: that may be a secret in the wrong place. Names of keys stay.
pub(crate) fn without_value(message: &str) -> String {
    for problem in ["invalid type", "invalid value", "unknown variant"] {
        if message.starts_with(problem) {
            // The last one: the value may hold the same words.
            let expected = message.rfind(", expected ");
            let expected = expected.and_then(|at| message.get(at..));
            return format!("{problem}{}", expected.unwrap_or_default());
        }
    }
    message.to_owned()
}

/// Far above any key.
const MAX_BYTES: u64 = 64 * 1024;

/// Reads a secret, without the white space around it. The file may be readable
/// by its owner and its group: that is how systemd hands over credentials,
/// and how root gives a service what it may read and not change.
pub fn read_secret(path: &Path) -> Result<Secret, SecretError> {
    let failed = |source| SecretError::Read {
        path: path.to_owned(),
        source,
    };
    // The permissions are those of the file that is read, even if another one
    // takes its name in the meantime.
    let file = File::open(path).map_err(failed)?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        let mode = file.metadata().map_err(failed)?.permissions().mode();
        if mode & 0o007 != 0 {
            return Err(SecretError::Exposed(path.to_owned()));
        }
    }
    let mut bytes = Vec::new();
    file.take(MAX_BYTES + 1)
        .read_to_end(&mut bytes)
        .map_err(failed)?;
    let text = String::from_utf8(bytes)
        .ok()
        .filter(|text| text.len() as u64 <= MAX_BYTES)
        .map(|text| text.trim().to_owned())
        .filter(|text| !text.is_empty());
    text.map(Secret)
        .ok_or_else(|| SecretError::Unusable(path.to_owned()))
}
