//! Accepted events on disk until the writer has stored them, so a crash loses none: JSON lines in
//! numbered segment files under `<data dir>/spool`. A segment is deleted once closed and fully stored.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

use super::writer::NewEvent;

/// A segment closes at this size…
const MAX_SEGMENT_BYTES: u64 = 8 * 1024 * 1024;
/// …or this long after it opened, so a quiet server's segments get deleted too.
const MAX_SEGMENT_AGE: Duration = Duration::from_secs(30);

pub struct Spool {
    dir: PathBuf,
    current: Option<Segment>,
    next_id: u64,
    /// Per segment: events appended, events stored, whether it's closed.
    progress: HashMap<u64, Progress>,
}

struct Segment {
    id: u64,
    file: File,
    bytes: u64,
    opened: Instant,
}

#[derive(Default)]
struct Progress {
    appended: u64,
    stored: u64,
    closed: bool,
}

impl Spool {
    /// A spool in `dir`, which must hold no segments: store what's left with `writer::recover` first.
    pub fn open(dir: &Path) -> std::io::Result<Self> {
        std::fs::create_dir_all(dir)?;
        let next_id = segment_ids(dir)?.into_iter().max().map_or(1, |id| id + 1);
        Ok(Self {
            dir: dir.to_owned(),
            current: None,
            next_id,
            progress: HashMap::new(),
        })
    }

    /// Writes `events` to the current segment; returns its id for [`Spool::stored`].
    pub fn append(&mut self, events: &[NewEvent]) -> std::io::Result<u64> {
        if self.current.as_ref().is_some_and(|segment| {
            segment.bytes >= MAX_SEGMENT_BYTES || segment.opened.elapsed() >= MAX_SEGMENT_AGE
        }) {
            self.close_current()?;
        }
        if self.current.is_none() {
            let id = self.next_id;
            self.next_id += 1;
            let file = OpenOptions::new()
                .create_new(true)
                .append(true)
                .open(self.path(id))?;
            self.current = Some(Segment {
                id,
                file,
                bytes: 0,
                opened: Instant::now(),
            });
        }
        let mut lines = Vec::new();
        for event in events {
            serde_json::to_writer(&mut lines, event)?;
            lines.push(b'\n');
        }
        let segment = self.current.as_mut().expect("opened above");
        segment.file.write_all(&lines)?;
        segment.bytes += lines.len() as u64;
        self.progress.entry(segment.id).or_default().appended += events.len() as u64;
        Ok(segment.id)
    }

    /// The writer stored `count` events of segment `id`.
    pub fn stored(&mut self, id: u64, count: u64) {
        if let Some(progress) = self.progress.get_mut(&id) {
            progress.stored += count;
        }
        self.delete_finished();
    }

    /// Flushes the current segment to the disk.
    pub fn sync(&mut self) -> std::io::Result<()> {
        match &self.current {
            Some(segment) => segment.file.sync_data(),
            None => Ok(()),
        }
    }

    /// Closes the current segment, deleting it if everything in it is stored.
    pub fn close_current(&mut self) -> std::io::Result<()> {
        if let Some(segment) = self.current.take() {
            segment.file.sync_data()?;
            self.progress.entry(segment.id).or_default().closed = true;
        }
        self.delete_finished();
        Ok(())
    }

    fn delete_finished(&mut self) {
        let finished: Vec<u64> = self
            .progress
            .iter()
            .filter(|(_, progress)| progress.closed && progress.stored >= progress.appended)
            .map(|(id, _)| *id)
            .collect();
        for id in finished {
            match std::fs::remove_file(self.path(id)) {
                Ok(()) => {
                    self.progress.remove(&id);
                }
                Err(error) => tracing::warn!(%error, id, "could not delete a stored spool segment"),
            }
        }
    }

    fn path(&self, id: u64) -> PathBuf {
        segment_path(&self.dir, id)
    }
}

fn segment_path(dir: &Path, id: u64) -> PathBuf {
    dir.join(format!("{id:020}.jsonl"))
}

fn segment_ids(dir: &Path) -> std::io::Result<Vec<u64>> {
    let mut ids = Vec::new();
    for entry in std::fs::read_dir(dir)? {
        let name = entry?.file_name();
        if let Some(id) = name
            .to_str()
            .and_then(|name| name.strip_suffix(".jsonl"))
            .and_then(|id| id.parse().ok())
        {
            ids.push(id);
        }
    }
    ids.sort_unstable();
    Ok(ids)
}

/// A previous run's segments, oldest first; their events may not all be stored.
pub fn segments(dir: &Path) -> std::io::Result<Vec<PathBuf>> {
    if !dir.exists() {
        return Ok(Vec::new());
    }
    Ok(segment_ids(dir)?
        .into_iter()
        .map(|id| segment_path(dir, id))
        .collect())
}

/// A segment's events, read a line at a time; a line cut short by the crash is skipped.
pub fn read(path: &Path) -> std::io::Result<impl Iterator<Item = NewEvent>> {
    let shown = path.display().to_string();
    let lines = BufReader::new(File::open(path)?).lines();
    Ok(lines
        .map_while(move |line| {
            line.inspect_err(
                |error| tracing::warn!(%error, path = %shown, "stopped reading a spool segment"),
            )
            .ok()
        })
        .filter_map(|line| match serde_json::from_str(&line) {
            Ok(event) => Some(event),
            Err(error) => {
                tracing::warn!(%error, "skipped an unreadable spool line");
                None
            }
        }))
}
