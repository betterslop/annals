use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;

use serde_json::Value;

use crate::core::event::Event;

pub mod claude;
pub mod codex;
pub mod opencode;
pub mod pi;

/// Turns the bytes of a provider's session file into events
pub trait Adapter {
    /// Reads the new content of `file` from byte `from`
    ///
    /// Returns the events and the offset to resume from. Each event's source
    /// offset is where its row starts. A file shorter than `from` is read from
    /// the start, so the first event then sits before `from`.
    fn read(&mut self, file: &Path, from: u64) -> io::Result<(Vec<Event>, u64)>;
}

/// The adapter that reads the files of a provider, Claude's for any name that is not another provider
pub fn adapter(provider: &str) -> Box<dyn Adapter> {
    match provider {
        "codex" => Box::new(codex::Codex),
        "pi" => Box::new(pi::Pi),
        "opencode" => Box::new(opencode::OpenCode),
        _ => Box::new(claude::Claude::default()),
    }
}

/// Reads the complete new lines of a `.jsonl` file as JSON rows
///
/// Starts at `offset` and moves it past the consumed bytes. A partial last
/// line stays unread. A file smaller than `offset` is read from the start.
/// Returns the rows and whether the file was read again from the start. Lines
/// that are not JSON are skipped.
pub fn read_rows(path: &Path, offset: &mut u64) -> io::Result<(Vec<Value>, bool)> {
    let (rows, reset) = read_rows_at(path, offset)?;
    Ok((rows.into_iter().map(|(_, row)| row).collect(), reset))
}

/// Reads like `read_rows`, and gives the byte offset where each row starts
pub fn read_rows_at(path: &Path, offset: &mut u64) -> io::Result<(Vec<(u64, Value)>, bool)> {
    let mut file = File::open(path)?;
    let reset = file.metadata()?.len() < *offset;
    if reset {
        *offset = 0;
    }
    file.seek(SeekFrom::Start(*offset))?;
    let mut buf = Vec::new();
    file.read_to_end(&mut buf)?;
    let Some(end) = buf.iter().rposition(|&b| b == b'\n') else {
        return Ok((Vec::new(), reset));
    };
    let mut start = *offset;
    *offset += end as u64 + 1;
    let mut rows = Vec::new();
    for line in buf[..end].split(|&b| b == b'\n') {
        if let Ok(row) = serde_json::from_slice::<Value>(line) {
            rows.push((start, row));
        }
        start += line.len() as u64 + 1;
    }
    Ok((rows, reset))
}
