//! The mail journal: one JSON record per line, each a message or thread as it
//! is now; the last one with an id wins. Every write reaches the disk before
//! the call that made it returns, so accepted mail survives any crash.
use super::{Change, Message, Thread};
use serde::{Deserialize, Serialize};
use std::fs::{File, OpenOptions};
use std::io::{self, Write};
use std::path::Path;

#[derive(Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
enum Record {
    Message(Box<Message>),
    Thread(Thread),
}

pub struct Journal {
    file: File,
    /// A write failed part way: the next one starts on a fresh line.
    torn: bool,
}

impl Journal {
    /// Opens (or creates) the journal and reads what it holds. A line that
    /// doesn't parse (cut short by a crash) is skipped, never fatal.
    pub fn open(path: &Path) -> io::Result<(Journal, Change)> {
        let mut change = Change::default();
        let text = match std::fs::read(path) {
            Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
            Err(e) if e.kind() == io::ErrorKind::NotFound => String::new(),
            Err(e) => return Err(e),
        };
        let mut skipped = 0;
        for line in text.lines().filter(|l| !l.trim().is_empty()) {
            match serde_json::from_str(line) {
                Ok(Record::Message(m)) => change.messages.push(*m),
                Ok(Record::Thread(t)) => change.threads.push(t),
                Err(_) => skipped += 1,
            }
        }
        if skipped > 0 {
            let _ = writeln!(io::stderr(), "core: mail journal {}: skipped {skipped} broken line(s)", path.display());
        }
        let file = OpenOptions::new().create(true).append(true).open(path)?;
        // A crash mid-line leaves no newline: what comes next must not join it.
        let torn = !text.is_empty() && !text.ends_with('\n');
        Ok((Journal { file, torn }, change))
    }

    pub fn append(&mut self, change: &Change) -> io::Result<()> {
        let mut out = Vec::new();
        if self.torn {
            out.push(b'\n');
        }
        let records = change.threads.iter().cloned().map(Record::Thread);
        for record in records.chain(change.messages.iter().map(|m| Record::Message(Box::new(m.clone())))) {
            serde_json::to_writer(&mut out, &record).map_err(io::Error::other)?;
            out.push(b'\n');
        }
        let result = self.file.write_all(&out).and_then(|()| self.file.sync_data());
        self.torn = result.is_err();
        result
    }
}
