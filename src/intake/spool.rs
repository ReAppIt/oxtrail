//! Accepted events as JSON lines in numbered segments under `<data dir>/spool` until stored. A 200 means they are
//! written (in the page cache), so a process crash loses none; before each batch the writer syncs all written so far,
//! so a power loss loses what came after its last sync. Stored, closed segments are deleted; a restart stores the rest.

use std::collections::HashMap;
use std::fs::{File, OpenOptions};
use std::io::{BufRead, BufReader, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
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
    /// Per segment that isn't deleted yet.
    progress: HashMap<u64, Progress>,
    /// A segment was created since the last sync, so the directory needs one too.
    created: bool,
}

struct Segment {
    id: u64,
    file: Arc<File>,
    bytes: u64,
    opened: Instant,
}

struct Progress {
    appended: u64,
    /// Appended events a finished sync covered.
    synced: u64,
    stored: u64,
    closed: bool,
    /// Dropped once the segment is closed and a sync has taken it.
    file: Option<Arc<File>>,
}

/// Events encoded as spool lines, outside the spool's lock.
pub struct Lines {
    bytes: Vec<u8>,
    events: u64,
}

impl Lines {
    pub fn new(events: &[NewEvent]) -> std::io::Result<Self> {
        let mut bytes = Vec::new();
        for event in events {
            serde_json::to_writer(&mut bytes, event)?;
            bytes.push(b'\n');
        }
        Ok(Self {
            bytes,
            events: events.len() as u64,
        })
    }
}

/// What the spool wrote since its last sync: [`Spool::unsynced`], then [`Unsynced::sync`] outside the lock,
/// then [`Spool::synced`].
pub struct Unsynced {
    /// Segment, its appended events when taken, its file.
    files: Vec<(u64, u64, Arc<File>)>,
    dir: Option<PathBuf>,
}

impl Unsynced {
    pub fn is_empty(&self) -> bool {
        self.files.is_empty() && self.dir.is_none()
    }

    /// Fsyncs the segments, then the directory if a segment was created; blocks, and logs what fails.
    pub fn sync(&self) {
        for (id, _, file) in &self.files {
            if let Err(error) = file.sync_data() {
                tracing::warn!(%error, id, "could not sync a spool segment");
            }
        }
        if let Some(dir) = &self.dir
            && let Err(error) = File::open(dir).and_then(|dir| dir.sync_all())
        {
            tracing::warn!(%error, "could not sync the spool directory");
        }
    }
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
            created: false,
        })
    }

    /// Writes `lines` to the current segment, without syncing; returns its id for [`Spool::stored`].
    pub fn append(&mut self, lines: &Lines) -> std::io::Result<u64> {
        if self.current.as_ref().is_some_and(|segment| {
            segment.bytes >= MAX_SEGMENT_BYTES || segment.opened.elapsed() >= MAX_SEGMENT_AGE
        }) {
            self.close_current();
        }
        if self.current.is_none() {
            let id = self.next_id;
            self.next_id += 1;
            let file = Arc::new(
                OpenOptions::new()
                    .create_new(true)
                    .append(true)
                    .open(self.path(id))?,
            );
            self.created = true;
            self.progress.insert(
                id,
                Progress {
                    appended: 0,
                    synced: 0,
                    stored: 0,
                    closed: false,
                    file: Some(file.clone()),
                },
            );
            self.current = Some(Segment {
                id,
                file,
                bytes: 0,
                opened: Instant::now(),
            });
        }
        let segment = self.current.as_mut().expect("opened above");
        (&*segment.file).write_all(&lines.bytes)?;
        segment.bytes += lines.bytes.len() as u64;
        if let Some(progress) = self.progress.get_mut(&segment.id) {
            progress.appended += lines.events;
        }
        Ok(segment.id)
    }

    /// Ends the current segment; the next append opens another.
    pub fn close_current(&mut self) {
        if let Some(segment) = self.current.take()
            && let Some(progress) = self.progress.get_mut(&segment.id)
        {
            progress.closed = true;
        }
    }

    /// Every segment with events no sync has covered, and the directory if a segment was created since.
    pub fn unsynced(&mut self) -> Unsynced {
        let mut files = Vec::new();
        for (&id, progress) in &mut self.progress {
            let file = match progress.closed {
                true => progress.file.take(),
                false => progress.file.clone(),
            };
            if let Some(file) = file
                && progress.appended > progress.synced
            {
                files.push((id, progress.appended, file));
            }
        }
        let dir = std::mem::take(&mut self.created).then(|| self.dir.clone());
        Unsynced { files, dir }
    }

    /// Records that `unsynced` was synced, whether or not each fsync succeeded.
    pub fn synced(&mut self, unsynced: &Unsynced) {
        for &(id, appended, _) in &unsynced.files {
            if let Some(progress) = self.progress.get_mut(&id) {
                progress.synced = progress.synced.max(appended);
            }
        }
    }

    /// Whether storing `events` (segment → count) next stores only events a finished sync covered.
    pub fn covers(&self, events: &HashMap<u64, u64>) -> bool {
        events.iter().all(|(id, count)| {
            self.progress
                .get(id)
                .is_some_and(|progress| progress.stored + count <= progress.synced)
        })
    }

    /// The writer stored `count` events of segment `id`.
    pub fn stored(&mut self, id: u64, count: u64) {
        if let Some(progress) = self.progress.get_mut(&id) {
            progress.stored += count;
        }
    }

    /// Forgets the closed segments whose events are all stored; returns their files, to delete outside the lock.
    pub fn finished(&mut self) -> Vec<PathBuf> {
        self.progress
            .extract_if(|_, progress| progress.closed && progress.stored >= progress.appended)
            .map(|(id, _)| segment_path(&self.dir, id))
            .collect()
    }

    fn path(&self, id: u64) -> PathBuf {
        segment_path(&self.dir, id)
    }
}

/// Deletes finished segments; blocks. One that stays is read again by the next start, which skips its stored events.
pub fn delete(paths: &[PathBuf]) {
    for path in paths {
        if let Err(error) = std::fs::remove_file(path) {
            tracing::warn!(%error, path = %path.display(), "could not delete a stored spool segment");
        }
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
