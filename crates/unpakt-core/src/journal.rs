//! On-disk record of a transaction's undo steps, written before each step runs.
//!
//! The file is JSON lines: a header line holding the [`Intent`], then one
//! line per [`Undo`] step in the order they were recorded.

use crate::error::{Error, IoResultExt, Result};
use crate::txn::Undo;
use serde::{Deserialize, Serialize};
use std::fs::{self, File};
use std::io::{Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

static COUNTER: AtomicU64 = AtomicU64::new(0);

/// What the manifest must show for the app once the operation has committed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum Expect {
    /// The app is installed at exactly this version.
    Current(String),
    /// The app is not installed.
    Absent,
}

/// The operation a journal belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Intent {
    pub app: String,
    pub expect: Expect,
}

pub(crate) struct Journal {
    file: File,
    path: PathBuf,
    /// Length of the file, and where the most recent record starts.
    len: u64,
    last_start: u64,
}

impl Journal {
    /// Creates `<dir>/<pid>-<n>.jsonl` holding the intent header, durably.
    pub(crate) fn create(dir: &Path, intent: &Intent) -> Result<Journal> {
        fs::create_dir_all(dir).at(dir)?;
        let n = COUNTER.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{}-{n}.jsonl", std::process::id()));
        let header = line(intent)?;
        let file = write_new(dir, &path, header.as_bytes())?;
        let len = header.len() as u64;
        Ok(Journal {
            file,
            path,
            len,
            last_start: len,
        })
    }

    /// Appends one step and syncs it to disk.
    pub(crate) fn record(&mut self, step: &Undo) -> Result<()> {
        let text = line(step)?;
        self.file.write_all(text.as_bytes()).at(&self.path)?;
        self.last_start = self.len;
        self.len += text.len() as u64;
        self.file.sync_data().at(&self.path)
    }

    /// Cuts the most recent record off again, for a step that did not happen.
    pub(crate) fn retract_last(&mut self) -> Result<()> {
        self.file.set_len(self.last_start).at(&self.path)?;
        self.file
            .seek(SeekFrom::Start(self.last_start))
            .at(&self.path)?;
        self.len = self.last_start;
        self.file.sync_data().at(&self.path)
    }

    pub(crate) fn path(&self) -> &Path {
        &self.path
    }
}

/// Creates `path` in `dir` holding `bytes`, durably. Leaves no file behind when
/// that fails, so an operation that never started has nothing to recover.
pub(crate) fn write_new(dir: &Path, path: &Path, bytes: &[u8]) -> Result<File> {
    let mut file = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path)
        .at(path)?;
    let written = file
        .write_all(bytes)
        .and_then(|()| file.sync_all())
        .at(path)
        .and_then(|()| File::open(dir).and_then(|d| d.sync_all()).at(dir));
    if let Err(e) = written {
        let _ = fs::remove_file(path);
        return Err(e);
    }
    Ok(file)
}

/// Sets the journal of a finished operation aside as `<name>.done`, durably.
/// Only its leftovers still matter: the app may change from here on, so it
/// must never again be judged against the manifest and undone.
pub(crate) fn set_done(path: &Path) -> Result<()> {
    let mut done = path.with_extension("done");
    let mut n = 0;
    while fs::symlink_metadata(&done).is_ok() {
        n += 1;
        done = path.with_extension(format!("{n}.done"));
    }
    fs::rename(path, &done).at(path)?;
    let dir = path.parent().unwrap_or(Path::new("."));
    File::open(dir).and_then(|d| d.sync_all()).at(dir)
}

fn line<T: Serialize>(value: &T) -> Result<String> {
    let mut s = serde_json::to_string(value).map_err(|e| Error::Parse(e.to_string()))?;
    s.push('\n');
    Ok(s)
}

/// Reads a journal, or returns `None` when its header line was never finished:
/// the header is on disk before the first step runs, so nothing was changed.
/// A torn or unparsable last line is ignored: its step was recorded before it
/// ran, so it never ran. Anything else unparsable is an error.
pub(crate) fn read(path: &Path) -> Result<Option<(Intent, Vec<Undo>)>> {
    let bytes = fs::read(path).at(path)?;
    let text = String::from_utf8_lossy(&bytes);
    let Some((header, _)) = text.split_once('\n') else {
        return Ok(None);
    };
    let mut lines: Vec<&str> = text.split('\n').collect();
    if lines.last() == Some(&"") {
        lines.pop();
    }
    let bad = |what: &str, e: serde_json::Error| {
        Error::Parse(format!("{what} in journal {}: {e}", path.display()))
    };
    let intent: Intent = serde_json::from_str(header).map_err(|e| bad("bad header", e))?;
    let mut steps = Vec::new();
    let last = lines.len() - 1;
    for (i, l) in lines.iter().enumerate().skip(1) {
        match serde_json::from_str::<Undo>(l) {
            Ok(step) => steps.push(step),
            Err(_) if i == last => {}
            Err(e) => return Err(bad(&format!("corrupt record on line {}", i + 1), e)),
        }
    }
    Ok(Some((intent, steps)))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn steps() -> Vec<Undo> {
        vec![
            Undo::RemoveDir("/d".into()),
            Undo::Restore {
                orig: "/a".into(),
                backup: "/.unpakt-bak-1-0-a".into(),
            },
            Undo::RemoveNew("/n".into()),
        ]
    }

    fn intent() -> Intent {
        Intent {
            app: "demo".into(),
            expect: Expect::Current("1.0.0".into()),
        }
    }

    fn written(dir: &Path) -> Journal {
        let mut j = Journal::create(dir, &intent()).unwrap();
        for s in steps() {
            j.record(&s).unwrap();
        }
        j
    }

    #[test]
    fn round_trips_intent_and_steps() {
        let tmp = tempfile::tempdir().unwrap();
        let j = written(&tmp.path().join("journal"));
        let (i, s) = read(j.path()).unwrap().unwrap();
        assert_eq!(i, intent());
        assert_eq!(s, steps());
    }

    #[test]
    fn torn_last_line_is_ignored() {
        let tmp = tempfile::tempdir().unwrap();
        let j = written(tmp.path());
        let mut f = fs::OpenOptions::new().append(true).open(j.path()).unwrap();
        f.write_all(b"{\"Restore\":{").unwrap();
        let (_, s) = read(j.path()).unwrap().unwrap();
        assert_eq!(s, steps());
    }

    #[test]
    fn bad_header_is_a_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        let p = tmp.path().join("j.jsonl");
        fs::write(&p, "garbage\n").unwrap();
        assert!(matches!(read(&p), Err(Error::Parse(_))));
    }

    #[test]
    fn corrupt_middle_line_is_a_parse_error() {
        let tmp = tempfile::tempdir().unwrap();
        let j = written(tmp.path());
        let text = fs::read_to_string(j.path()).unwrap();
        let mut lines: Vec<&str> = text.lines().collect();
        lines[2] = "{not json";
        fs::write(j.path(), lines.join("\n") + "\n").unwrap();
        assert!(matches!(read(j.path()), Err(Error::Parse(_))));
    }
}
