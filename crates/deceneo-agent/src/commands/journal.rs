//! The journal of the commands: one JSON object per line, only ever added to.
//!
//! A command has a line when it is accepted (`started`) and one when it is
//! over; one that was refused after its signature was checked has a single
//! line. What matters is that the id is there: a command whose outcome is
//! missing, because the machine went down in the meantime, has been used all
//! the same.
//!
//! A power loss can cut the last line. Since a line is on the disk before its
//! command runs, a cut line is a command that did not run, and it is removed.
//! Anything else that cannot be read means that the file is damaged and that
//! ids may be missing: then the journal cannot be used, and it is left alone
//! for somebody to look at.

use std::collections::BTreeMap;
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::os::unix::fs::OpenOptionsExt;
use std::path::{Path, PathBuf};

use deceneo_proto::UnixMs;
use serde::{Deserialize, Serialize};

/// Above this many lines the journal is written again without the old ones.
const MAX_LINES: usize = 1000;
/// How long after its expiry a command is still remembered. It would be
/// refused as expired anyway: the margin is for a clock that is set back.
const KEEP_MS: i64 = 24 * 3600 * 1000;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(super) enum Outcome {
    /// Accepted, not known to be over.
    Started,
    Succeeded,
    Failed,
    Rejected,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub(super) struct Entry {
    pub(super) id: String,
    pub(super) action: String,
    pub(super) outcome: Outcome,
    /// When the line was written.
    pub(super) at: UnixMs,
    pub(super) expires_at: UnixMs,
}

pub(super) struct Journal {
    path: PathBuf,
    /// `None` until it is read, and after a failure: what is on the disk is
    /// then uncertain, so it is read again.
    contents: Option<Contents>,
    /// The name of the file may not be on the disk yet: the file is new, or it
    /// has replaced another one. After a power loss the lines would be gone,
    /// or the old journal back.
    unsynced_name: bool,
}

#[derive(Default)]
struct Contents {
    /// The last line of every command.
    entries: BTreeMap<String, Entry>,
    lines: usize,
}

impl Contents {
    fn add(&mut self, entry: Entry) {
        self.lines += 1;
        self.entries.insert(entry.id.clone(), entry);
    }
}

impl Journal {
    /// Nothing is read until it is needed.
    pub(super) fn new(path: PathBuf) -> Self {
        Self {
            path,
            contents: None,
            // Nobody knows how the agent ended the last time.
            unsynced_name: true,
        }
    }

    /// The last line about the command, if there is one.
    pub(super) fn find(&mut self, id: &str) -> io::Result<Option<&Entry>> {
        Ok(self.contents()?.entries.get(id))
    }

    /// Adds a line. When this returns `Ok` the line is on the disk.
    pub(super) fn append(&mut self, entry: Entry) -> io::Result<()> {
        self.unsynced_name |= self.contents()?.lines == 0;
        let mut line = serde_json::to_vec(&entry)?;
        line.push(b'\n');
        let mut file = append_to(&self.path)?;
        // First: if it fails no id has been used up.
        if self.unsynced_name {
            sync_directory(&self.path)?;
            self.unsynced_name = false;
        }
        // Forgotten until the line is safe: half of it may have been written.
        let contents = self.contents.take();
        file.write_all(&line)?;
        file.sync_all()?;
        if let Some(mut contents) = contents {
            contents.add(entry);
            self.contents = Some(contents);
        }
        Ok(())
    }

    /// Forgets the commands that expired long ago, if the journal has grown.
    /// `now` must come from a clock that is known to be right.
    pub(super) fn trim(&mut self, now: UnixMs) -> io::Result<()> {
        let path = self.path.clone();
        let contents = self.contents()?;
        let recent = |entry: &Entry| entry.expires_at.0.saturating_add(KEEP_MS) >= now.0;
        let kept = contents.entries.values().filter(|entry| recent(entry));
        if contents.lines <= MAX_LINES || kept.clone().count() == contents.lines {
            return Ok(());
        }
        let mut text = Vec::new();
        for entry in kept {
            serde_json::to_writer(&mut text, entry)?;
            text.push(b'\n');
        }
        // The old journal stays whole until the new one is on the disk.
        let mut draft = path.clone().into_os_string();
        draft.push(".new");
        let draft = PathBuf::from(draft);
        let mut file = OpenOptions::new()
            .write(true)
            .create(true)
            .truncate(true)
            .mode(0o600)
            .open(&draft)?;
        file.write_all(&text)?;
        file.sync_all()?;
        std::fs::rename(&draft, &path)?;
        contents.entries.retain(|_, entry| recent(entry));
        contents.lines = contents.entries.len();
        // The next line waits for the new name to be on the disk.
        self.unsynced_name = true;
        Ok(())
    }

    fn contents(&mut self) -> io::Result<&mut Contents> {
        let contents = match self.contents.take() {
            Some(contents) => contents,
            None => read(&self.path)?,
        };
        Ok(self.contents.insert(contents))
    }
}

fn append_to(path: &Path) -> io::Result<File> {
    OpenOptions::new()
        .append(true)
        .create(true)
        .mode(0o600)
        .open(path)
}

/// Makes the name of a new file survive a power loss.
fn sync_directory(path: &Path) -> io::Result<()> {
    match path.parent() {
        Some(parent) => File::open(parent)?.sync_all(),
        None => Ok(()),
    }
}

/// Reads the journal and repairs its last line. No file is an empty journal.
fn read(path: &Path) -> io::Result<Contents> {
    let bytes = match std::fs::read(path) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(Contents::default()),
        Err(error) => return Err(error),
    };
    let mut contents = Contents::default();
    let whole = bytes
        .iter()
        .rposition(|byte| *byte == b'\n')
        .map_or(0, |last| last + 1);
    let (lines, tail) = bytes.split_at(whole);
    for line in lines.split_inclusive(|byte| *byte == b'\n') {
        contents.add(serde_json::from_slice(line)?);
    }
    if !tail.is_empty() {
        let mut file = append_to(path)?;
        match serde_json::from_slice(tail) {
            // Only the end of the line is missing.
            Ok(entry) => {
                contents.add(entry);
                file.write_all(b"\n")?;
            }
            Err(_) => {
                tracing::warn!("the last line of the command journal was cut: removed");
                file.set_len(u64::try_from(whole).unwrap_or(u64::MAX))?;
            }
        }
        file.sync_all()?;
    }
    Ok(contents)
}
