//! Secrets in files.

use std::fs::{self, File, OpenOptions};
use std::io::{Read, Write};
use std::os::unix::fs::{OpenOptionsExt, PermissionsExt};
use std::path::{Path, PathBuf};

use anyhow::{Context, bail};

/// Far above any token, key or hash.
const MAX_BYTES: u64 = 64 * 1024;

/// Reads a secret. The file may be readable by its owner and its group, as the
/// gateway accepts for the same file, and as systemd hands over a credential. No
/// error repeats any of it.
pub(crate) fn read_secret(path: &Path) -> anyhow::Result<String> {
    let name = path.display();
    let file = File::open(path).with_context(|| format!("cannot read {name}"))?;
    // Of the file that is read, whatever happens to its name in the meantime.
    let mode = file.metadata()?.permissions().mode();
    if mode & 0o007 != 0 {
        bail!("{name} holds a secret and others can use it: chmod o= {name}");
    }
    let mut text = String::new();
    let read = file.take(MAX_BYTES + 1).read_to_string(&mut text);
    if read.is_err() || text.len() as u64 > MAX_BYTES || text.trim().is_empty() {
        bail!("{name} is empty, too large, or not text");
    }
    Ok(text)
}

/// Writes a secret that only its owner can read, in the place of the one that is
/// there. In one step: whatever happens, there is the old one or the new one.
pub(crate) fn replace_secret(path: &Path, text: &str) -> anyhow::Result<()> {
    let (new, mut file) = beside(path)?;
    let written = file
        .write_all(text.as_bytes())
        .and_then(|()| file.sync_all())
        .and_then(|()| fs::rename(&new, path));
    if written.is_err() {
        let _ = fs::remove_file(&new);
    }
    written.with_context(|| format!("cannot write {}", path.display()))?;
    // The name too has to be on the disk. Not every file system can do this.
    let directory = path
        .parent()
        .filter(|parent| !parent.as_os_str().is_empty());
    let _ = File::open(directory.unwrap_or(Path::new("."))).and_then(|file| file.sync_all());
    Ok(())
}

/// Whether [`replace_secret`] has where to write. It leaves nothing there.
pub(crate) fn check_replaceable(path: &Path) -> anyhow::Result<()> {
    let (new, _) = beside(path)?;
    fs::remove_file(&new).with_context(|| format!("cannot remove {}", new.display()))
}

/// A new file, only for its owner, that will take the place of `path`.
fn beside(path: &Path) -> anyhow::Result<(PathBuf, File)> {
    let mut new = path.as_os_str().to_owned();
    new.push(".new");
    let new = PathBuf::from(new);
    // There is one if the power went off at the wrong time. If it cannot go, the
    // next step says why.
    let _ = fs::remove_file(&new);
    let file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(&new)
        .with_context(|| format!("cannot write {}", new.display()))?;
    Ok((new, file))
}
