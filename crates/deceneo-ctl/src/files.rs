//! Secrets in files.

use std::fs::{File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::Path;

use anyhow::{Context, bail};

/// Far above any key or token.
const MAX_BYTES: u64 = 64 * 1024;

/// Who may have access to a secret besides its owner.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Shared {
    Nobody,
    /// Its group too, as the gateway accepts for the same file.
    Group,
}

/// Reads a secret. No error repeats any of it.
pub fn read(path: &Path, shared: Shared) -> anyhow::Result<String> {
    let name = path.display();
    let file = File::open(path).with_context(|| format!("cannot read {name}"))?;
    // Of the file that is read, whatever happens to its name in the meantime.
    let mode = file.metadata()?.permissions().mode();
    let (forbidden, remedy) = match shared {
        Shared::Nobody => (0o077, "go="),
        Shared::Group => (0o007, "o="),
    };
    if mode & forbidden != 0 {
        bail!("{name} holds a secret and others can use it: chmod {remedy} {name}");
    }
    let mut text = String::new();
    let read = file.take(MAX_BYTES + 1).read_to_string(&mut text);
    if read.is_err() || text.len() as u64 > MAX_BYTES || text.trim().is_empty() {
        bail!("{name} is empty, too large, or not text");
    }
    Ok(text)
}

/// Writes a secret into a new file that only its owner can use. Never over
/// another one: that could be a key which is still needed.
pub fn create(path: &Path, text: &str) -> anyhow::Result<()> {
    let name = path.display();
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .with_context(|| format!("cannot create {name}"))?;
    file.write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .with_context(|| format!("cannot write {name}"))
}
