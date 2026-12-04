//! Symbol sets on disk, and JavaScript frames resolved against them at intake (docs/compat/errors.md §6).
//! Adapted from PostHog's cymbal (`rust/cymbal`, MIT, Copyright (c) 2023 PostHog).

use std::collections::{HashMap, HashSet};
use std::hash::{DefaultHasher, Hash, Hasher};
use std::io::BufReader;
use std::path::PathBuf;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, OnceLock, PoisonError, mpsc};
use std::time::{Duration, Instant};

use serde_json::{Map, Value, json};
use sha2::{Digest, Sha256};
use toasty::stmt::Type;

use super::apple::{self, Images};
use super::frames::FrameRecord;
use super::native::Index;
use super::releases::{self, Hints};
use super::{Frame, container, dsym, ids};
use crate::api::rows::Binds;
use crate::clock::now_ms;
use crate::models::ErrorRelease;

/// The largest symbol set PostHog's CLI uploads and its API takes.
pub const MAX_SET_BYTES: u64 = 100 * 1024 * 1024;
/// Symbol sets on disk, all projects together, unless `OXTRAIL_SYMBOL_SETS_MAX_GB` says otherwise.
pub const DEFAULT_MAX_TOTAL_BYTES: u64 = 10 * 1024 * 1024 * 1024;
/// A source and its map, decompressed; cymbal allows 512 MiB.
const MAX_DECOMPRESSED_BYTES: usize = 64 * 1024 * 1024;
/// Parsed maps kept in memory, by [`Parsed::weight`].
const CACHE_BYTES: usize = 128 * 1024 * 1024;
/// Sets waiting for the parser; past it, their frames wait for a later event.
const QUEUE: usize = 64;
/// How long one event waits for the database and the parser.
const BUDGET: Duration = Duration::from_secs(2);
/// Chunk ids one event may name.
const MAX_REFS: usize = 1_000;
/// cymbal's `CONTEXT_LINE_COUNT`.
const CONTEXT_LINES: usize = 15;
/// A chunk id without a set is looked up again after this.
const MISSING_FOR: Duration = Duration::from_secs(60);
/// `last_used` is written at most this often, as PostHog writes it.
const LAST_USED_EVERY_MS: i64 = 12 * 60 * 60 * 1000;
/// An event's properties past this after resolution keep their raw frames: 7/8 of intake's limit.
const MAX_RESOLVED_BYTES: usize = crate::intake::MAX_EVENT_BYTES / 8 * 7;
/// How long a frame record handed to the writer isn't handed over again unchanged.
const RECORDED_FOR: Duration = Duration::from_secs(10 * 60);
/// Tokens walked back from a frame to find the function it is in.
const NAME_WINDOW: usize = 4_096;

/// The project's symbol sets: where their files are, and the maps parsed from them.
#[derive(Clone)]
pub struct Symbols(Arc<Inner>);

struct Inner {
    db: toasty::Db,
    dir: PathBuf,
    max_total_bytes: u64,
    shared: Arc<Shared>,
    parser: OnceLock<mpsc::SyncSender<Job>>,
    missing: Mutex<HashMap<(uuid::Uuid, String), Instant>>,
    recorded: Mutex<HashMap<(uuid::Uuid, String), (u64, Instant)>>,
    downloads: Mutex<HashMap<String, (uuid::Uuid, uuid::Uuid, i64)>>,
    native: Arc<NativeShared>,
    builder: OnceLock<mpsc::SyncSender<Build>>,
}

/// What the parser thread and the resolving threads share.
#[derive(Default)]
struct Shared {
    cache: Mutex<Cache>,
    loading: Mutex<HashMap<Key, Arc<Slot>>>,
}

/// A stored file: its set and when it was finished.
type Key = (uuid::Uuid, i64);

type Outcome = Result<Arc<Parsed>, String>;

#[derive(Default)]
struct Slot {
    result: Mutex<Option<Outcome>>,
    done: Condvar,
    /// An event already waited out its budget for this parse; later ones don't wait.
    slow: std::sync::atomic::AtomicBool,
}

#[derive(Default)]
struct Cache {
    entries: HashMap<Key, (Outcome, u64)>,
    tick: u64,
    bytes: usize,
}

struct Job {
    key: Key,
    path: PathBuf,
}

fn lock<T>(mutex: &Mutex<T>) -> MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(PoisonError::into_inner)
}

impl Symbols {
    /// Files go under `dir`, created when the first upload arrives.
    pub fn new(db: toasty::Db, dir: PathBuf, max_total_bytes: u64) -> Self {
        Self(Arc::new(Inner {
            db,
            dir,
            max_total_bytes,
            shared: Arc::default(),
            parser: OnceLock::new(),
            missing: Mutex::default(),
            recorded: Mutex::default(),
            downloads: Mutex::default(),
            native: Arc::default(),
            builder: OnceLock::new(),
        }))
    }

    /// [`Symbols::new`], removing uploads a previous run left half written.
    pub fn open(db: toasty::Db, dir: PathBuf, max_total_bytes: u64) -> std::io::Result<Self> {
        if let Ok(projects) = std::fs::read_dir(&dir) {
            for project in projects.flatten() {
                for file in std::fs::read_dir(project.path())
                    .into_iter()
                    .flatten()
                    .flatten()
                {
                    if file.file_name().to_string_lossy().ends_with(".part") {
                        std::fs::remove_file(file.path())?;
                    }
                }
            }
        }
        Ok(Self::new(db, dir, max_total_bytes))
    }

    pub fn max_total_bytes(&self) -> u64 {
        self.0.max_total_bytes
    }

    fn project_dir(&self, project: uuid::Uuid) -> PathBuf {
        self.0.dir.join(project.to_string())
    }

    /// The finished file of a set.
    pub fn stored(&self, project: uuid::Uuid, set: uuid::Uuid) -> PathBuf {
        self.project_dir(project).join(set.to_string())
    }

    /// An upload waiting for `bulk_finish_upload`.
    pub fn pending(&self, project: uuid::Uuid, set: uuid::Uuid) -> PathBuf {
        self.project_dir(project).join(format!("{set}.pending"))
    }

    /// A new file for an upload in progress, in a directory that exists.
    pub async fn part(&self, project: uuid::Uuid, set: uuid::Uuid) -> std::io::Result<PathBuf> {
        let dir = self.project_dir(project);
        tokio::fs::create_dir_all(&dir).await?;
        Ok(dir.join(format!("{set}.{}.part", uuid::Uuid::new_v4().simple())))
    }

    /// A set's native index, built from its dSYM.
    pub fn index_path(&self, project: uuid::Uuid, set: uuid::Uuid) -> PathBuf {
        self.project_dir(project).join(format!("{set}.index"))
    }

    /// Forgets what is known of a set: its parsed map or index, and that its chunk id had none.
    pub fn forget(&self, project: uuid::Uuid, set: uuid::Uuid, reference: &str) {
        lock(&self.0.native.cache).retain(|key, _| key.0 != set);
        let mut cache = lock(&self.0.shared.cache);
        let stale: Vec<Key> = cache
            .entries
            .keys()
            .filter(|key| key.0 == set)
            .copied()
            .collect();
        for key in stale {
            cache.remove(&key);
        }
        drop(cache);
        lock(&self.0.missing).remove(&(project, reference.to_owned()));
    }

    /// A URL token that lets its bearer download a set's file for an hour.
    pub fn download_token(&self, project: uuid::Uuid, set: uuid::Uuid) -> anyhow::Result<String> {
        let token = crate::projects::new_key("")?;
        let now = now_ms();
        let mut downloads = lock(&self.0.downloads);
        downloads.retain(|_, (_, _, expires)| *expires > now);
        if downloads.len() >= 10_000 {
            downloads.clear();
        }
        downloads.insert(sha256_hex(&token), (project, set, now + 60 * 60 * 1000));
        Ok(token)
    }

    /// The project and set a download token is for, while it is valid.
    pub fn download_target(&self, token: &str) -> Option<(uuid::Uuid, uuid::Uuid)> {
        let downloads = lock(&self.0.downloads);
        let (project, set, expires) = downloads.get(&sha256_hex(token))?;
        (*expires > now_ms()).then_some((*project, *set))
    }

    /// Resolves the `$exception_list` frames that carry a chunk id against the project's symbol sets,
    /// and sets `$exception_release`; returns the frames to keep. Runs off the async workers.
    pub fn resolve(
        &self,
        project: uuid::Uuid,
        properties: &mut Map<String, Value>,
    ) -> Vec<FrameRecord> {
        let started = Instant::now();
        let refs = chunk_refs(properties);
        let hints = Hints::read(properties);
        if refs.is_empty() && hints.is_empty() {
            return Vec::new();
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return Vec::new();
        };
        let wanted: Vec<String> = {
            let mut missing = lock(&self.0.missing);
            missing.retain(|_, since| since.elapsed() < MISSING_FOR);
            refs.into_iter()
                .filter(|reference| !missing.contains_key(&(project, reference.clone())))
                .collect()
        };
        let found = handle.block_on(async {
            tokio::time::timeout(BUDGET, lookup(&self.0.db, project, &wanted, &hints)).await
        });
        let found = match found {
            Ok(Ok(found)) => found,
            Ok(Err(error)) => {
                tracing::warn!(%error, "looking up symbol sets failed; frames stay unresolved");
                Found::default()
            }
            Err(_) => {
                tracing::warn!("looking up symbol sets took too long; frames stay unresolved");
                Found::default()
            }
        };
        {
            let mut missing = lock(&self.0.missing);
            if missing.len() > 10_000 {
                missing.clear();
            }
            for reference in wanted
                .iter()
                .filter(|reference| !found.sets.contains_key(*reference))
            {
                missing.insert((project, reference.clone()), Instant::now());
            }
        }

        let maps = self.maps(project, &found, started + BUDGET);
        let mut records = Vec::new();
        let mut used = HashSet::new();
        let raw = (!maps.is_empty() || !wanted.is_empty())
            .then(|| properties.get("$exception_list").cloned())
            .flatten();
        if let Some(Value::Array(items)) = properties.get_mut("$exception_list") {
            for item in items {
                let Some(stack) = item.get_mut("stacktrace") else {
                    continue;
                };
                if stack.get("type").and_then(Value::as_str) == Some("resolved") {
                    continue;
                }
                let Some(frames) = stack.get("frames").and_then(Value::as_array) else {
                    continue;
                };
                if !frames.iter().any(|frame| chunk_ref(frame).is_some()) {
                    continue;
                }
                let resolved: Vec<Value> = frames
                    .iter()
                    .map(|raw| {
                        let (frame, record) = resolve_frame(raw, &found, &maps);
                        if let Some((set, context)) = record {
                            used.insert(set);
                            let contents = frame.to_string();
                            records.push(FrameRecord {
                                raw_id: frame["raw_id"].as_str().unwrap_or_default().to_owned(),
                                symbol_set_id: Some(set),
                                contents,
                                resolved: true,
                                context,
                            });
                        }
                        frame
                    })
                    .collect();
                *stack = json!({ "type": "resolved", "frames": resolved });
            }
        }

        // Resolved frames are larger; an event they would push near intake's limit keeps its raw ones.
        if let Some(raw) = raw
            && serde_json::to_vec(&*properties).map_or(0, |bytes| bytes.len()) > MAX_RESOLVED_BYTES
        {
            properties.insert("$exception_list".into(), raw);
            records.clear();
            used.clear();
        }
        let release = found
            .release_by_id
            .as_ref()
            .or(found.release_by_hash.as_ref())
            .or_else(|| {
                found
                    .sets
                    .values()
                    .filter(|set| used.contains(&set.id))
                    .filter_map(|set| set.release_id.and_then(|id| found.set_releases.get(&id)))
                    .max_by_key(|release| (release.created_at_ms, release.id))
            });
        if let Some(release) = release {
            releases::apply(properties, release);
        }
        self.touch(
            &handle,
            found.sets.values().filter(|set| used.contains(&set.id)),
        );
        self.new_records(project, records)
    }

    /// Parsed maps of the sets found, each waited for until `deadline`.
    fn maps(
        &self,
        project: uuid::Uuid,
        found: &Found,
        deadline: Instant,
    ) -> HashMap<uuid::Uuid, Outcome> {
        let mut waiting = Vec::new();
        let mut maps = HashMap::new();
        for set in found.sets.values() {
            if let Some(reason) = &set.failure_reason {
                maps.insert(set.id, Err(reason.clone()));
                continue;
            }
            let Some(uploaded) = set.uploaded_at_ms.filter(|_| set.ready()) else {
                continue;
            };
            let key = (set.id, uploaded);
            if let Some(outcome) = lock(&self.0.shared.cache).get(&key) {
                maps.insert(set.id, outcome);
                continue;
            }
            if let Some(slot) = self.load(key, self.stored(project, set.id)) {
                waiting.push((set.id, slot));
            }
        }
        for (set, slot) in waiting {
            let result = lock(&slot.result);
            let timeout = match slot.slow.load(std::sync::atomic::Ordering::Relaxed) {
                true => Duration::ZERO,
                false => deadline.saturating_duration_since(Instant::now()),
            };
            let (result, waited) = slot
                .done
                .wait_timeout_while(result, timeout, |result| result.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            match result.clone() {
                Some(outcome) => {
                    maps.insert(set, outcome);
                }
                None if waited.timed_out() => {
                    slot.slow.store(true, std::sync::atomic::Ordering::Relaxed)
                }
                None => {}
            }
        }
        maps
    }

    /// The slot a parse of `key` completes, queued unless one already is; `None` when the queue is full.
    fn load(&self, key: Key, path: PathBuf) -> Option<Arc<Slot>> {
        let mut loading = lock(&self.0.shared.loading);
        if let Some(slot) = loading.get(&key) {
            return Some(slot.clone());
        }
        let sender = self.0.parser.get_or_init(|| self.start_parser());
        let slot = Arc::new(Slot::default());
        match sender.try_send(Job { key, path }) {
            Ok(()) => {
                loading.insert(key, slot.clone());
                Some(slot)
            }
            Err(_) => None,
        }
    }

    /// One thread parses maps, one at a time, so a burst of new sets can't multiply their memory.
    fn start_parser(&self) -> mpsc::SyncSender<Job> {
        let (sender, receiver) = mpsc::sync_channel::<Job>(QUEUE);
        let shared = self.0.shared.clone();
        let db = self.0.db.clone();
        let handle = tokio::runtime::Handle::try_current().ok();
        let spawned = std::thread::Builder::new()
            .name("oxtrail-symbols".to_owned())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    let parsed = std::panic::catch_unwind(|| parse(&job.path))
                        .unwrap_or_else(|_| Err("The parser failed on this map".to_owned()));
                    let source_map =
                        container::kind_of(&job.path) == Some(container::SOURCE_AND_MAP);
                    if let (Err(reason), Some(handle), true) = (&parsed, &handle, source_map) {
                        handle.spawn(record_failure(db.clone(), job.key.0, reason.clone()));
                    }
                    let outcome = parsed.map(Arc::new);
                    lock(&shared.cache).insert(job.key, outcome.clone());
                    let slot = lock(&shared.loading).remove(&job.key);
                    if let Some(slot) = slot {
                        *lock(&slot.result) = Some(outcome);
                        slot.done.notify_all();
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "the symbol set parser didn't start");
        }
        sender
    }

    /// Writes `last_used` of the sets an event used, at most every 12 hours each.
    fn touch<'a>(&self, handle: &tokio::runtime::Handle, sets: impl Iterator<Item = &'a SetRow>) {
        let now = now_ms();
        let stale: Vec<uuid::Uuid> = sets
            .filter(|set| {
                set.last_used_ms
                    .is_none_or(|used| now - used >= LAST_USED_EVERY_MS)
            })
            .map(|set| set.id)
            .collect();
        if stale.is_empty() {
            return;
        }
        let mut db = self.0.db.clone();
        handle.spawn(async move {
            for id in stale {
                let written = toasty::sql::statement(
                    "UPDATE error_symbol_sets SET last_used_ms = ?1 WHERE id = ?2",
                )
                .bind(now)
                .bind(id.as_bytes().to_vec())
                .exec(&mut db)
                .await;
                if let Err(error) = written {
                    tracing::warn!(%error, "noting a symbol set's use failed");
                }
            }
        });
    }

    /// The records not handed to the writer lately in the same form; a record lost with its event
    /// (a refused request) is handed over again after [`RECORDED_FOR`].
    fn new_records(&self, project: uuid::Uuid, records: Vec<FrameRecord>) -> Vec<FrameRecord> {
        let mut recorded = lock(&self.0.recorded);
        if recorded.len() > 100_000 {
            recorded.clear();
        }
        records
            .into_iter()
            .filter(|record| {
                let mut hasher = DefaultHasher::new();
                (&record.contents, &record.context, record.symbol_set_id).hash(&mut hasher);
                let hash = hasher.finish();
                let key = (project, record.raw_id.clone());
                let fresh = recorded
                    .get(&key)
                    .is_some_and(|(known, at)| *known == hash && at.elapsed() < RECORDED_FOR);
                if !fresh {
                    recorded.insert(key, (hash, Instant::now()));
                }
                !fresh
            })
            .collect()
    }
}

impl Cache {
    fn get(&mut self, key: &Key) -> Option<Outcome> {
        self.tick += 1;
        let tick = self.tick;
        let (outcome, used) = self.entries.get_mut(key)?;
        *used = tick;
        Some(outcome.clone())
    }

    fn insert(&mut self, key: Key, outcome: Outcome) {
        self.remove(&key);
        self.tick += 1;
        self.bytes += weight(&outcome);
        self.entries.insert(key, (outcome, self.tick));
        while self.bytes > CACHE_BYTES && self.entries.len() > 1 {
            let oldest = self
                .entries
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| *key);
            match oldest {
                Some(oldest) => self.remove(&oldest),
                None => break,
            }
        }
    }

    fn remove(&mut self, key: &Key) {
        if let Some((outcome, _)) = self.entries.remove(key) {
            self.bytes = self.bytes.saturating_sub(weight(&outcome));
        }
    }
}

fn weight(outcome: &Outcome) -> usize {
    outcome.as_ref().map_or(256, |parsed| parsed.weight)
}

async fn record_failure(mut db: toasty::Db, set: uuid::Uuid, reason: String) {
    let written =
        toasty::sql::statement("UPDATE error_symbol_sets SET failure_reason = ?1 WHERE id = ?2")
            .bind(reason)
            .bind(set.as_bytes().to_vec())
            .exec(&mut db)
            .await;
    if let Err(error) = written {
        tracing::warn!(%error, "noting a broken symbol set failed");
    }
}

/// Apple frames one event may resolve; the rest keep cymbal's failure frame.
pub const MAX_NATIVE_FRAMES: usize = 1_000;
/// dSYMs waiting for the index builder.
const BUILDS: usize = 64;
/// Opened indexes kept.
const INDEXES: usize = 256;

type NativeOutcome = Result<Arc<Index>, String>;

/// Opened indexes, and the builds being waited for.
#[derive(Default)]
struct NativeShared {
    cache: Mutex<HashMap<Key, (NativeOutcome, u64)>>,
    tick: std::sync::atomic::AtomicU64,
    loading: Mutex<HashMap<Key, Arc<NativeSlot>>>,
}

#[derive(Default)]
struct NativeSlot {
    result: Mutex<Option<NativeOutcome>>,
    done: Condvar,
    slow: std::sync::atomic::AtomicBool,
}

struct Build {
    key: Key,
    project: uuid::Uuid,
    reference: String,
}

impl NativeShared {
    fn get(&self, key: &Key) -> Option<NativeOutcome> {
        let tick = self.tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut cache = lock(&self.cache);
        let (outcome, used) = cache.get_mut(key)?;
        *used = tick;
        Some(outcome.clone())
    }

    fn insert(&self, key: Key, outcome: NativeOutcome) {
        let tick = self.tick.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
        let mut cache = lock(&self.cache);
        cache.insert(key, (outcome, tick));
        while cache.len() > INDEXES {
            let oldest = cache
                .iter()
                .min_by_key(|(_, (_, used))| *used)
                .map(|(key, _)| *key);
            match oldest {
                Some(oldest) => cache.remove(&oldest),
                None => break,
            };
        }
    }
}

impl Symbols {
    /// Queues the index of a finished dSYM set; events that need it before it is built wait for it.
    pub fn queue_index(
        &self,
        project: uuid::Uuid,
        set: uuid::Uuid,
        uploaded_at_ms: i64,
        reference: &str,
    ) {
        let _ = self.load_index(project, (set, uploaded_at_ms), reference);
    }

    /// The slot a build of `key` completes, queued unless one already is; `None` when the queue is full.
    fn load_index(
        &self,
        project: uuid::Uuid,
        key: Key,
        reference: &str,
    ) -> Option<Arc<NativeSlot>> {
        let mut loading = lock(&self.0.native.loading);
        if let Some(slot) = loading.get(&key) {
            return Some(slot.clone());
        }
        let sender = self.0.builder.get_or_init(|| self.start_builder());
        let slot = Arc::new(NativeSlot::default());
        let job = Build {
            key,
            project,
            reference: reference.to_owned(),
        };
        match sender.try_send(job) {
            Ok(()) => {
                loading.insert(key, slot.clone());
                Some(slot)
            }
            Err(_) => None,
        }
    }

    /// One thread builds indexes, one at a time: a burst of uploads can't multiply their memory.
    fn start_builder(&self) -> mpsc::SyncSender<Build> {
        let (sender, receiver) = mpsc::sync_channel::<Build>(BUILDS);
        let native = self.0.native.clone();
        let db = self.0.db.clone();
        let dir = self.0.dir.clone();
        let max_total_bytes = self.0.max_total_bytes;
        let handle = tokio::runtime::Handle::try_current().ok();
        let spawned = std::thread::Builder::new()
            .name("oxtrail-dsym".to_owned())
            .spawn(move || {
                while let Ok(job) = receiver.recv() {
                    let project_dir = dir.join(job.project.to_string());
                    let set = project_dir.join(job.key.0.to_string());
                    let index = project_dir.join(format!("{}.index", job.key.0));
                    let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                        build_index(&set, &index, &job, &db, handle.as_ref(), max_total_bytes)
                    }))
                    .unwrap_or_else(|_| {
                        Err(Unbuilt::Failed("the reader failed on this file".to_owned()))
                    });
                    let outcome = match outcome {
                        Ok(index) => Ok(Arc::new(index)),
                        Err(Unbuilt::Failed(reason)) => {
                            let reason = format!("Invalid debug file: {reason}");
                            if let Some(handle) = &handle {
                                handle.spawn(record_failure(db.clone(), job.key.0, reason.clone()));
                            }
                            Err(reason)
                        }
                        Err(Unbuilt::Skipped(reason)) => Err(reason),
                    };
                    native.insert(job.key, outcome.clone());
                    let slot = lock(&native.loading).remove(&job.key);
                    if let Some(slot) = slot {
                        *lock(&slot.result) = Some(outcome);
                        slot.done.notify_all();
                    }
                }
            });
        if let Err(error) = spawned {
            tracing::error!(%error, "the dSYM index builder didn't start");
        }
        sender
    }

    /// Indexes of the dSYM sets found, each waited for until `deadline`.
    fn indexes(
        &self,
        project: uuid::Uuid,
        found: &Found,
        deadline: Instant,
    ) -> HashMap<uuid::Uuid, NativeOutcome> {
        let mut waiting = Vec::new();
        let mut indexes = HashMap::new();
        for (reference, set) in &found.sets {
            if let Some(reason) = &set.failure_reason {
                indexes.insert(set.id, Err(reason.clone()));
                continue;
            }
            let Some(uploaded) = set.uploaded_at_ms.filter(|_| set.ready()) else {
                continue;
            };
            let key = (set.id, uploaded);
            if let Some(outcome) = self.0.native.get(&key) {
                indexes.insert(set.id, outcome);
                continue;
            }
            if let Some(slot) = self.load_index(project, key, reference) {
                waiting.push((set.id, slot));
            }
        }
        for (set, slot) in waiting {
            let result = lock(&slot.result);
            let timeout = match slot.slow.load(std::sync::atomic::Ordering::Relaxed) {
                true => Duration::ZERO,
                false => deadline.saturating_duration_since(Instant::now()),
            };
            let (result, waited) = slot
                .done
                .wait_timeout_while(result, timeout, |result| result.is_none())
                .unwrap_or_else(PoisonError::into_inner);
            match result.clone() {
                Some(outcome) => {
                    indexes.insert(set, outcome);
                }
                None if waited.timed_out() => {
                    slot.slow.store(true, std::sync::atomic::Ordering::Relaxed)
                }
                None => {}
            }
        }
        indexes
    }

    /// Resolves the `apple` frames of the raw stacks in `$exception_list` against the project's dSYMs,
    /// within the budget that began at `started`; returns the frame records to keep.
    pub fn resolve_native(
        &self,
        project: uuid::Uuid,
        properties: &mut Map<String, Value>,
        started: Instant,
    ) -> Vec<FrameRecord> {
        let deadline = started + BUDGET;
        let apple = |item: &Value| {
            item.pointer("/stacktrace/type").and_then(Value::as_str) != Some("resolved")
                && item
                    .pointer("/stacktrace/frames")
                    .and_then(Value::as_array)
                    .is_some_and(|frames| frames.iter().any(is_apple))
        };
        let has_apple = properties
            .get("$exception_list")
            .and_then(Value::as_array)
            .is_some_and(|items| items.iter().any(apple));
        if !has_apple {
            return Vec::new();
        }
        let Ok(handle) = tokio::runtime::Handle::try_current() else {
            return Vec::new();
        };
        let images = Images::read(properties);
        let mut wanted = Vec::new();
        {
            let mut seen = HashSet::new();
            let mut missing = lock(&self.0.missing);
            missing.retain(|_, since| since.elapsed() < MISSING_FOR);
            let frames = properties
                .get("$exception_list")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter(|item| apple(item))
                .filter_map(|item| item.pointer("/stacktrace/frames").and_then(Value::as_array))
                .flatten()
                .filter(|frame| is_apple(frame))
                .take(MAX_NATIVE_FRAMES);
            for frame in frames {
                if let Some((image, _)) = images.relative(frame) {
                    let id = image.debug_id.to_uppercase();
                    if wanted.len() < MAX_REFS
                        && !missing.contains_key(&(project, id.clone()))
                        && seen.insert(id.clone())
                    {
                        wanted.push(id);
                    }
                }
            }
        }
        let found = match wanted.is_empty() {
            true => Found::default(),
            false => {
                let wait = deadline.saturating_duration_since(Instant::now());
                match handle.block_on(async {
                    tokio::time::timeout(
                        wait,
                        lookup(&self.0.db, project, &wanted, &Hints::default()),
                    )
                    .await
                }) {
                    Ok(Ok(found)) => found,
                    Ok(Err(error)) => {
                        tracing::warn!(%error, "looking up dSYMs failed; frames stay unresolved");
                        Found::default()
                    }
                    Err(_) => {
                        tracing::warn!("looking up dSYMs took too long; frames stay unresolved");
                        Found::default()
                    }
                }
            }
        };
        {
            let mut missing = lock(&self.0.missing);
            if missing.len() > 10_000 {
                missing.clear();
            }
            for reference in wanted
                .iter()
                .filter(|reference| !found.sets.contains_key(*reference))
            {
                missing.insert((project, reference.clone()), Instant::now());
            }
        }
        let indexes = self.indexes(project, &found, deadline);
        let raw = properties.get("$exception_list").cloned();
        let mut resolver = Native {
            images: &images,
            found: &found,
            indexes: &indexes,
            deadline,
            left: MAX_NATIVE_FRAMES,
            records: Vec::new(),
            used: HashSet::new(),
        };
        if let Some(Value::Array(items)) = properties.get_mut("$exception_list") {
            for item in items.iter_mut().filter(|item| apple(item)) {
                let Some(stack) = item.get_mut("stacktrace") else {
                    continue;
                };
                let frames: Vec<Value> = stack
                    .get("frames")
                    .and_then(Value::as_array)
                    .into_iter()
                    .flatten()
                    .flat_map(|raw| resolver.frame(raw))
                    .collect();
                *stack = json!({ "type": "resolved", "frames": frames });
            }
        }
        let Native {
            mut records,
            mut used,
            ..
        } = resolver;
        if let Some(raw) = raw
            && serde_json::to_vec(&*properties).map_or(0, |bytes| bytes.len()) > MAX_RESOLVED_BYTES
        {
            properties.insert("$exception_list".into(), raw);
            records.clear();
            used.clear();
        }
        if !properties.contains_key("$exception_release")
            && let Some(release) = found
                .sets
                .values()
                .filter(|set| used.contains(&set.id))
                .filter_map(|set| set.release_id.and_then(|id| found.set_releases.get(&id)))
                .max_by_key(|release| (release.created_at_ms, release.id))
        {
            releases::apply(properties, release);
        }
        self.touch(
            &handle,
            found.sets.values().filter(|set| used.contains(&set.id)),
        );
        self.new_records(project, records)
    }
}

/// Why no index came of a build: the set is broken (and marked so), or it isn't a dSYM.
enum Unbuilt {
    Failed(String),
    Skipped(String),
}

/// Opens the set's index, building it first when it is missing or for an earlier upload.
fn build_index(
    set: &std::path::Path,
    index: &std::path::Path,
    job: &Build,
    db: &toasty::Db,
    handle: Option<&tokio::runtime::Handle>,
    max_total_bytes: u64,
) -> Result<Index, Unbuilt> {
    let uploaded = job.key.1;
    if let Some(opened) = Index::open(index, uploaded) {
        return Ok(opened);
    }
    match container::kind_of(set) {
        Some(container::APPLE_DSYM) => {}
        Some(kind) => {
            return Err(Unbuilt::Skipped(format!(
                "Symbol set type {kind} isn't a dSYM"
            )));
        }
        None => {
            return Err(Unbuilt::Skipped(
                "The symbol set's file can't be read".to_owned(),
            ));
        }
    }
    let bytes = dsym::build(
        set,
        index,
        uploaded,
        &job.reference,
        dsym::Limits::default(),
    )
    .map_err(Unbuilt::Failed)?;
    if let Some(handle) = handle {
        let stored = handle
            .block_on(super::symbol_sets::stored_bytes_in(db))
            .unwrap_or(0);
        if stored.saturating_add(bytes) > max_total_bytes {
            let _ = std::fs::remove_file(index);
            return Err(Unbuilt::Failed(format!(
                "its index of {bytes} bytes would take symbol sets past OXTRAIL_SYMBOL_SETS_MAX_GB"
            )));
        }
        let mut db = db.clone();
        let written = handle.block_on(
            toasty::sql::statement(
                "UPDATE error_symbol_sets SET index_size = ?1 WHERE id = ?2 AND uploaded_at_ms = ?3",
            )
            .bind(i64::try_from(bytes).unwrap_or(i64::MAX))
            .bind(job.key.0.as_bytes().to_vec())
            .bind(uploaded)
            .exec(&mut db),
        );
        if let Err(error) = written {
            tracing::warn!(%error, "noting a symbol index's size failed");
        }
    }
    Index::open(index, uploaded)
        .ok_or_else(|| Unbuilt::Skipped("The index can't be read".to_owned()))
}

fn is_apple(frame: &Value) -> bool {
    frame.get("platform").and_then(Value::as_str) == Some("apple")
}

/// One event's Apple frames, resolved in order against the indexes found.
struct Native<'a> {
    images: &'a Images,
    found: &'a Found,
    indexes: &'a HashMap<uuid::Uuid, NativeOutcome>,
    deadline: Instant,
    left: usize,
    records: Vec<FrameRecord>,
    used: HashSet<uuid::Uuid>,
}

impl Native<'_> {
    /// The frames a raw frame resolves to: one per inline level, outermost first.
    fn frame(&mut self, raw: &Value) -> Vec<Value> {
        if !is_apple(raw) {
            return vec![super::frame(raw).to_json(raw, ids::raw_id(raw, self.images, 0))];
        }
        let failed = |reason: String| {
            vec![apple::failure(raw, Some(reason)).to_json(raw, ids::raw_id(raw, self.images, 0))]
        };
        if self.left == 0 {
            return failed(format!(
                "Frames past the first {MAX_NATIVE_FRAMES} of an event aren't resolved"
            ));
        }
        self.left -= 1;
        let text = |key: &str| raw.get(key).and_then(Value::as_str);
        let Some(instruction) = text("instruction_addr").and_then(apple::address) else {
            return failed("Invalid address format: missing instruction_addr".to_owned());
        };
        let frame_image = text("image_addr").and_then(apple::address);
        let Some(image) = self.images.find(instruction, frame_image) else {
            return failed("No matching debug image found for frame".to_owned());
        };
        let Some(relative) = instruction.checked_sub(image.image_addr) else {
            return failed(format!(
                "Invalid address format: instruction_addr {instruction:#x} < image_addr {:#x}",
                image.image_addr
            ));
        };
        let address = relative.saturating_sub(1);
        let Some(set) = self.found.sets.get(&image.debug_id.to_uppercase()) else {
            return failed(format!("No dSYM uploaded for debug_id: {}", image.debug_id));
        };
        let index = match self.indexes.get(&set.id) {
            Some(Ok(index)) => index,
            Some(Err(reason)) => return failed(format!("Failed to parse dSYM: {reason}")),
            None => {
                return failed(format!(
                    "The dSYM for debug_id {} is still being read",
                    image.debug_id
                ));
            }
        };
        if Instant::now() > self.deadline {
            return failed("Resolution ran out of time".to_owned());
        }
        let levels = match index.lookup(address) {
            Ok(levels) if levels.is_empty() => {
                return failed(format!("Symbol not found at address: {address:#x}"));
            }
            Ok(levels) => levels,
            Err(reason) => return failed(format!("Failed to parse dSYM: {reason}")),
        };
        self.used.insert(set.id);
        let client = raw.get("in_app").and_then(Value::as_bool).unwrap_or(true);
        let module = text("module").map(str::to_owned);
        levels
            .into_iter()
            .rev()
            .enumerate()
            .map(|(part, level)| {
                let source = level
                    .path
                    .as_deref()
                    .map(|path| path.rsplit('/').next().unwrap_or(path).to_owned());
                let frame = Frame {
                    in_app: apple::in_app(
                        client,
                        module.as_deref(),
                        level.path.as_deref().or(source.as_deref()),
                    ),
                    lang: apple::lang(source.as_deref()).to_owned(),
                    source,
                    module: module.clone(),
                    mangled_name: level.mangled.unwrap_or_else(|| level.name.clone()),
                    resolved_name: Some(sanitize(&level.name)),
                    line: (level.line > 0).then_some(u64::from(level.line)),
                    resolved: true,
                    ..Frame::default()
                };
                let raw_id = ids::raw_id(raw, self.images, part);
                let json = frame.to_json(raw, raw_id.clone());
                self.records.push(FrameRecord {
                    raw_id,
                    symbol_set_id: Some(set.id),
                    contents: json.to_string(),
                    resolved: true,
                    context: None,
                });
                json
            })
            .collect()
    }
}

pub(crate) fn sha256_hex(text: &str) -> String {
    super::hex(&Sha256::digest(text.as_bytes()))
}

/// A symbol set as resolution needs it.
#[derive(Debug, Clone)]
struct SetRow {
    id: uuid::Uuid,
    release_id: Option<uuid::Uuid>,
    content_hash: Option<String>,
    size: Option<i64>,
    uploaded_at_ms: Option<i64>,
    failure_reason: Option<String>,
    last_used_ms: Option<i64>,
}

impl SetRow {
    /// Finished and not being replaced.
    fn ready(&self) -> bool {
        self.content_hash.is_some() && self.size.is_some()
    }
}

#[derive(Default)]
struct Found {
    sets: HashMap<String, SetRow>,
    release_by_id: Option<ErrorRelease>,
    release_by_hash: Option<ErrorRelease>,
    set_releases: HashMap<uuid::Uuid, ErrorRelease>,
}

async fn lookup(
    db: &toasty::Db,
    project: uuid::Uuid,
    refs: &[String],
    hints: &Hints,
) -> toasty::Result<Found> {
    let mut found = Found::default();
    for chunk in refs.chunks(500) {
        let mut binds = Binds::new(project);
        let placeholders: Vec<String> = chunk
            .iter()
            .map(|reference| binds.text(reference))
            .collect();
        let sql = format!(
            "SELECT id, CAST(reference AS TEXT), release_id, CAST(content_hash AS TEXT), CAST(size AS INTEGER), \
             CAST(uploaded_at_ms AS INTEGER), CAST(failure_reason AS TEXT), CAST(last_used_ms AS INTEGER) \
             FROM error_symbol_sets WHERE project_id = ?1 AND reference IN ({})",
            placeholders.join(", ")
        );
        let rows = binds
            .query(
                db,
                &sql,
                &[
                    Type::Bytes,
                    Type::String,
                    Type::Bytes,
                    Type::String,
                    Type::I64,
                    Type::I64,
                    Type::String,
                    Type::I64,
                ],
            )
            .await?;
        for row in rows {
            found.sets.insert(
                row.text(1),
                SetRow {
                    id: row.uuid(0),
                    release_id: row.optional_uuid(2),
                    content_hash: row.optional_text(3),
                    size: row.optional_int(4),
                    uploaded_at_ms: row.optional_int(5),
                    failure_reason: row.optional_text(6),
                    last_used_ms: row.optional_int(7),
                },
            );
        }
    }
    let mut db = db.clone();
    if let Some(id) = hints.id {
        found.release_by_id = ErrorRelease::filter_by_id(id)
            .first()
            .exec(&mut db)
            .await?
            .filter(|release| release.project_id == project);
    }
    if found.release_by_id.is_none()
        && let Some(hash) = &hints.hash
    {
        found.release_by_hash = ErrorRelease::filter_by_project_id_and_hash_id(project, hash)
            .first()
            .exec(&mut db)
            .await?;
    }
    let release_ids: HashSet<uuid::Uuid> = found
        .sets
        .values()
        .filter_map(|set| set.release_id)
        .collect();
    for id in release_ids {
        if let Some(release) = ErrorRelease::filter_by_id(id).first().exec(&mut db).await? {
            found.set_releases.insert(id, release);
        }
    }
    Ok(found)
}

/// The chunk id a JavaScript frame names, as posthog-js sets it.
fn chunk_ref(frame: &Value) -> Option<&str> {
    let platform = frame.get("platform").and_then(Value::as_str);
    if !matches!(platform, Some("web:javascript" | "javascript")) {
        return None;
    }
    frame
        .get("chunk_id")
        .or_else(|| frame.get("chunkId"))
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty() && id.len() <= 256)
}

/// Every chunk id the event's raw stack traces name, at most [`MAX_REFS`].
fn chunk_refs(properties: &Map<String, Value>) -> Vec<String> {
    let mut refs = Vec::new();
    let mut seen = HashSet::new();
    let items = properties
        .get("$exception_list")
        .and_then(Value::as_array)
        .into_iter()
        .flatten();
    for item in items {
        let Some(stack) = item.get("stacktrace") else {
            continue;
        };
        if stack.get("type").and_then(Value::as_str) == Some("resolved") {
            continue;
        }
        for frame in stack
            .get("frames")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            if let Some(reference) = chunk_ref(frame)
                && refs.len() < MAX_REFS
                && seen.insert(reference)
            {
                refs.push(reference.to_owned());
            }
        }
    }
    refs
}

/// One raw frame as cymbal resolves it, and the set and context to record when a map resolved it.
fn resolve_frame(
    raw: &Value,
    found: &Found,
    maps: &HashMap<uuid::Uuid, Outcome>,
) -> (Value, Option<(uuid::Uuid, Option<String>)>) {
    let plain = super::frame(raw);
    let (Some(reference), Some(line), Some(column)) = (chunk_ref(raw), plain.line, plain.column)
    else {
        return (plain.to_json(raw, js_id(raw)), None);
    };
    let set = found.sets.get(reference);
    let outcome = set.and_then(|set| maps.get(&set.id));
    let failed = |reason: String, minified: bool| {
        let mut frame = plain.clone();
        if minified {
            frame.resolved_name = None;
            frame.resolved = false;
        }
        frame.resolve_failure = Some(reason);
        frame.to_json(raw, js_id(raw))
    };
    match (set, outcome) {
        (Some(set), Some(Ok(parsed))) => match parsed.lookup(line, column, &plain.mangled_name) {
            Some(found) => {
                let in_app = plain.in_app && !found.ignored && !is_dependency(&found.source);
                let frame = Frame {
                    suspicious: found.source.contains("posthog-js@"),
                    source: Some(found.source),
                    resolved_name: found.name,
                    line: Some(found.line),
                    column: Some(found.column),
                    in_app,
                    resolved: true,
                    resolve_failure: None,
                    ..plain.clone()
                };
                (
                    frame.to_json(raw, js_id(raw)),
                    Some((set.id, found.context.map(|context| context.to_string()))),
                )
            }
            None => (
                failed(
                    format!(
                        "Token not found for frame: {}:{line}:{column}",
                        plain.mangled_name
                    ),
                    true,
                ),
                None,
            ),
        },
        (Some(_), Some(Err(reason))) => {
            (failed(format!("Invalid source map: {reason}"), true), None)
        }
        _ => (
            failed(
                format!("No sourcemap uploaded for chunk id: {reference}"),
                !plain.resolved,
            ),
            None,
        ),
    }
}

/// The raw id of a JavaScript frame, which has no debug image.
fn js_id(raw: &Value) -> String {
    ids::raw_id(raw, &Images::default(), 0)
}

/// cymbal's: frames of `node_modules` and Kotlin Compose aren't the app's.
fn is_dependency(source: &str) -> bool {
    let normal = source.replace('\\', "/");
    normal.contains("node_modules")
        || normal.contains("/kotlin/androidx/compose/")
        || normal.contains("/kotlin/org/jetbrains/compose/")
}

/// NUL as U+FFFD and runs of 50 or more blanks as `<ws trimmed>`, as cymbal cleans names and sources.
fn sanitize(text: &str) -> String {
    static BLANKS: std::sync::LazyLock<regex::Regex> =
        std::sync::LazyLock::new(|| regex::Regex::new(r"\s{50,}").expect("valid regex"));
    BLANKS
        .replace_all(&text.replace('\0', "\u{fffd}"), "<ws trimmed>")
        .into_owned()
}

/// A minified script and its map, parsed.
pub(crate) struct Parsed {
    map: sourcemap::SourceMap,
    minified: Minified,
    ignored: HashSet<u32>,
    weight: usize,
}

/// Where a frame's position leads in the original source.
pub(crate) struct Location {
    pub source: String,
    pub name: Option<String>,
    pub line: u64,
    pub column: u64,
    pub ignored: bool,
    pub context: Option<Value>,
}

/// Reads and parses a stored source-and-map container.
fn parse(path: &std::path::Path) -> Result<Parsed, String> {
    let file = std::fs::File::open(path)
        .map_err(|error| format!("The symbol set's file can't be read: {error}"))?;
    let pair = container::source_and_map(BufReader::new(file), MAX_DECOMPRESSED_BYTES)
        .map_err(|error| format!("JSDataError: {error}"))?;
    Parsed::new(pair.minified_source, &pair.sourcemap)
}

#[derive(serde::Deserialize)]
struct LegacyIgnoreList {
    #[serde(default, rename = "x_google_ignoreList")]
    list: Vec<u32>,
}

impl Parsed {
    pub(crate) fn new(minified_source: String, sourcemap: &str) -> Result<Self, String> {
        let map = match sourcemap::decode_slice(sourcemap.as_bytes())
            .map_err(|error| error.to_string())?
        {
            sourcemap::DecodedMap::Regular(map) => map,
            sourcemap::DecodedMap::Index(index) => {
                index.flatten().map_err(|error| error.to_string())?
            }
            sourcemap::DecodedMap::Hermes(_) => {
                return Err("Hermes maps aren't resolved yet".to_owned());
            }
        };
        let mut ignored: HashSet<u32> = map.ignore_list().copied().collect();
        if sourcemap.contains("\"x_google_ignoreList\"")
            && let Ok(legacy) = serde_json::from_str::<LegacyIgnoreList>(sourcemap)
        {
            ignored.extend(legacy.list);
        }
        let weight =
            minified_source.len() + 2 * sourcemap.len() + 64 * map.get_token_count() as usize;
        Ok(Self {
            map,
            minified: Minified::new(minified_source),
            ignored,
            weight,
        })
    }

    /// The original position of a 1-based minified line and column, as symbolic finds it: a mapped
    /// token on that same line.
    pub(crate) fn lookup(&self, line: u64, column: u64, function: &str) -> Option<Location> {
        let line = u32::try_from(line.checked_sub(1)?).ok()?;
        let column = u32::try_from(column.checked_sub(1)?).ok()?;
        let index = self.token_at(line, column)?;
        let token = self.map.get_token(index)?;
        if token.get_dst_line() != line || !token.has_source() {
            return None;
        }
        let source = token.get_source()?;
        let original_line = token.get_src_line();
        let context = self
            .map
            .get_source_contents(token.get_src_id())
            .and_then(|text| context(text, original_line as usize));
        Some(Location {
            source: sanitize(source),
            name: self
                .function_name(index, function)
                .map(|name| sanitize(&name)),
            line: u64::from(original_line) + 1,
            column: u64::from(token.get_src_col()) + 1,
            ignored: self.ignored.contains(&token.get_src_id()),
            context,
        })
    }

    /// The index of the last token at or before a 0-based position.
    fn token_at(&self, line: u32, column: u32) -> Option<usize> {
        let count = self.map.get_token_count() as usize;
        let (mut low, mut high) = (0, count);
        while low < high {
            let middle = (low + high) / 2;
            let token = self.map.get_token(middle)?;
            if (token.get_dst_line(), token.get_dst_col()) <= (line, column) {
                low = middle + 1;
            } else {
                high = middle;
            }
        }
        low.checked_sub(1)
    }

    /// The original name of the function a frame is in: the nearest earlier `function name`, else
    /// `name = <function>`, whose token the map names.
    fn function_name(&self, index: usize, function: &str) -> Option<String> {
        let mut candidates = vec![function];
        if let Some((_, last)) = function.rsplit_once('.') {
            candidates.push(last);
        }
        candidates.retain(|name| !name.is_empty() && name.chars().all(is_identifier_char));
        if candidates.is_empty() {
            return None;
        }
        let first = index.saturating_sub(NAME_WINDOW);
        for declared in [Minified::after_function, Minified::assigned_function] {
            for at in (first..=index).rev() {
                let Some(token) = self.map.get_token(at) else {
                    continue;
                };
                let Some(original) = token.get_name() else {
                    continue;
                };
                let Some(start) = self
                    .minified
                    .offset(token.get_dst_line(), token.get_dst_col())
                else {
                    continue;
                };
                let text = &self.minified.text[start..];
                let identifier = &text[..text
                    .find(|c: char| !is_identifier_char(c))
                    .unwrap_or(text.len())];
                if candidates.contains(&identifier)
                    && declared(&self.minified, start, identifier.len())
                {
                    return Some(original.to_owned());
                }
            }
        }
        None
    }
}

fn is_identifier_char(c: char) -> bool {
    c == '_' || c == '$' || c.is_alphanumeric()
}

/// cymbal's context: up to 16 lines before (by its slicing), the line, and 15 after, each cut to 300
/// characters; line numbers 1-based.
fn context(text: &str, line: usize) -> Option<Value> {
    let numbered = |(number, text): (usize, &str)| {
        let mut cut: String = text.chars().take(300).collect();
        if text.len() > cut.len() {
            cut.push_str("...✂️");
        }
        json!({ "number": number + 1, "line": cut.replace('\0', "\u{fffd}") })
    };
    let start = line.saturating_sub(CONTEXT_LINES).saturating_sub(1);
    let mut lines = text.lines().enumerate().skip(start);
    let before: Vec<Value> = (&mut lines).take(line - start).map(numbered).collect();
    let current = lines.next().map(numbered)?;
    let after: Vec<Value> = lines.take(CONTEXT_LINES).map(numbered).collect();
    Some(json!({ "before": before, "line": current, "after": after }))
}

/// The minified script, with what turns a map's UTF-16 columns into byte offsets.
struct Minified {
    text: String,
    /// Byte ranges of the lines.
    lines: Vec<(usize, usize)>,
    /// Per line, after each character wider in UTF-8 than in UTF-16: its UTF-16 column and byte offset.
    wide: Vec<Vec<(u32, usize)>>,
}

impl Minified {
    fn new(text: String) -> Self {
        let mut lines = Vec::new();
        let mut wide = Vec::new();
        let mut start = 0;
        for line in text.split_inclusive('\n') {
            let content = line.trim_end_matches('\n').trim_end_matches('\r');
            let mut marks = Vec::new();
            if !content.is_ascii() {
                let mut column = 0u32;
                for (at, c) in content.char_indices() {
                    column += c.len_utf16() as u32;
                    if c.len_utf8() != c.len_utf16() {
                        marks.push((column, at + c.len_utf8()));
                    }
                }
            }
            lines.push((start, start + content.len()));
            wide.push(marks);
            start += line.len();
        }
        Self { text, lines, wide }
    }

    /// The byte offset of a 0-based line and UTF-16 column.
    fn offset(&self, line: u32, column: u32) -> Option<usize> {
        let (start, end) = *self.lines.get(line as usize)?;
        let marks = &self.wide[line as usize];
        let (from_column, from_byte) = match marks.partition_point(|(at, _)| *at <= column) {
            0 => (0, 0),
            after => marks[after - 1],
        };
        let at = start + from_byte + (column - from_column) as usize;
        (at < end && self.text.is_char_boundary(at)).then_some(at)
    }

    /// Whether the identifier at `start` follows the `function` keyword.
    fn after_function(&self, start: usize, _length: usize) -> bool {
        self.text[..start]
            .trim_end_matches([' ', '\t', '*'])
            .strip_suffix("function")
            .is_some_and(|rest| !rest.ends_with(is_identifier_char))
    }

    /// Whether the identifier at `start` is assigned a function: `function`, `async`, arrow parameters.
    fn assigned_function(&self, start: usize, length: usize) -> bool {
        let after = self.text[start + length..].trim_start_matches([' ', '\t']);
        let Some(value) = after
            .strip_prefix('=')
            .filter(|value| !value.starts_with(['=', '>']))
        else {
            return false;
        };
        let value = value.trim_start_matches([' ', '\t']);
        if value.starts_with("function") || value.starts_with("async") || value.starts_with('(') {
            return true;
        }
        let parameter = value
            .find(|c: char| !is_identifier_char(c))
            .unwrap_or(value.len());
        parameter > 0
            && value[parameter..]
                .trim_start_matches([' ', '\t'])
                .starts_with("=>")
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// PostHog's CLI test case (`cli/tests/_cases/inject`, MIT): a chunk after `sourcemap inject`.
    const CHUNK: &str = "!function(){try{var e=\"undefined\"!=typeof window?window:\"undefined\"!=typeof global?global:\"undefined\"!=typeof globalThis?globalThis:\"undefined\"!=typeof self?self:{},n=(new e.Error).stack;n&&(e._posthogChunkIds=e._posthogChunkIds||{},e._posthogChunkIds[n]=\"00000-00000-00000\")}catch(e){}}();import{j as r,R as o}from\"./index-D_JuKIur.js\";function e(){const t=new Error(\"Exception created\");throw o.captureException(t),t}function c(){return r.jsx(\"button\",{onClick:()=>e(),children:\"Create exception\"})}export{c as default};\n//# sourceMappingURL=chunk.js.map\n\n//# chunkId=00000-00000-00000";
    pub(crate) const MAP: &str = r#"{"chunk_id":"00000-00000-00000","file":"error-button-BPm7RXMz.js","mappings":"iVAEA,SAASA,GAAiB,CAChB,MAAAC,EAAQ,IAAI,MAAM,mBAAmB,EAC3CC,MAAAA,EAAQ,iBAAiBD,CAAK,EACxBA,CACV,CAEA,SAAwBE,GAAc,CAClC,aAAQ,SAAO,CAAA,QAAS,IAAMH,IAAkB,SAAgB,mBAAA,CACpE","names":["throwException","error","posthog","ErrorButton"],"sources":["../../src/error-button.tsx"],"sourcesContent":["import { posthog } from 'posthog-js'\n\nfunction throwException() {\n    const error = new Error('Exception created')\n    posthog.captureException(error)\n    throw error\n}\n\nexport default function ErrorButton() {\n    return <button onClick={() => throwException()}>Create exception</button>\n}\n"],"version":3}"#;

    #[test]
    fn a_throw_resolves_to_its_function_line_and_context() {
        let parsed = Parsed::new(CHUNK.to_owned(), MAP).unwrap();
        // A browser's stack points where the error was made: `new Error`.
        let column = CHUNK.find("new Error").unwrap() as u64 + 1;
        let found = parsed.lookup(1, column, "e").unwrap();
        assert_eq!(found.source, "../../src/error-button.tsx");
        assert_eq!((found.line, found.column), (4, 19));
        assert_eq!(found.name.as_deref(), Some("throwException"));
        let context = found.context.unwrap();
        assert_eq!(
            context["line"],
            json!({ "number": 4, "line": "    const error = new Error('Exception created')" })
        );
        assert_eq!(context["before"].as_array().unwrap().len(), 3);
        assert_eq!(context["after"][0]["number"], 5);
        assert!(
            parsed.lookup(2, 1, "e").is_none(),
            "no token on the comment line"
        );
    }

    #[test]
    fn columns_count_utf16_past_wide_characters() {
        let minified = Minified::new("a=\"€😀\";function b(){}\nc".to_owned());
        let function = "a=\"€😀\";".encode_utf16().count() as u32;
        let at = minified.offset(0, function).unwrap();
        assert!(minified.text[at..].starts_with("function b"));
        assert_eq!(minified.offset(1, 0), Some(minified.text.len() - 1));
        assert!(minified.after_function(at + 9, 1));
        let arrows = Minified::new("let a=e=>e,b=()=>1,c=new Error;".to_owned());
        assert!(arrows.assigned_function(4, 1));
        assert!(arrows.assigned_function(11, 1));
        assert!(!arrows.assigned_function(19, 1));
    }
}
