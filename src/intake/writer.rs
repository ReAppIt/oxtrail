use std::collections::{HashMap, HashSet, VecDeque};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::{OwnedSemaphorePermit, Semaphore, mpsc, oneshot};
use tokio::task::JoinHandle;

use super::spool::{self, Lines, Spool};

use crate::definitions::{Known, Sightings};
use crate::errors::ExceptionStep;
use crate::errors::store::Linked;
use crate::models::Event;
use crate::persons::PersonStep;
use crate::persons::store::{self, EventRef};

/// Most events written in one transaction…
const MAX_BATCH: usize = 1_000;
/// …and most of their bytes, as [`NewEvent::weight`] counts them.
const MAX_BATCH_BYTES: usize = 16 * 1024 * 1024;
/// Bytes of events, logs and recordings waiting in memory; past it intake answers 503.
pub const MAX_QUEUED_BYTES: usize = 256 * 1024 * 1024;
/// The queue's budget is counted in units of this many bytes.
const BUDGET_UNIT: usize = 1024;

/// An event accepted by intake, waiting to be written.
#[derive(Debug, Clone, serde::Serialize, serde::Deserialize)]
pub struct NewEvent {
    pub uuid: uuid::Uuid,
    pub project_id: uuid::Uuid,
    pub event: String,
    pub distinct_id: String,
    pub timestamp_ms: i64,
    pub received_at_ms: i64,
    pub properties: String,
    pub ip: Option<String>,
    pub person: PersonStep,
    /// For `$exception` events: the fingerprint and its issue's proposal.
    #[serde(default)]
    pub exception: Option<ExceptionStep>,
}

impl NewEvent {
    /// Roughly the memory it takes while queued: twice its properties, for the person changes
    /// read from them, and its other fields.
    pub fn weight(&self) -> usize {
        256 + 2 * self.properties.len()
            + self.event.len()
            + self.distinct_id.len()
            + self.exception.as_ref().map_or(0, ExceptionStep::weight)
    }
}

/// Intake can't take the events now (queue full, or the spool unwritable): answer 503 so the SDK retries.
#[derive(Debug, PartialEq, Eq)]
pub struct QueueFull;

/// Hands events, in batches, and logs and recordings to the one task that writes the big tables.
#[derive(Clone)]
pub struct EventWriter {
    sender: mpsc::Sender<Queued>,
    jobs: mpsc::Sender<Job>,
    spool: Option<Arc<Mutex<Spool>>>,
    /// [`MAX_QUEUED_BYTES`] in [`BUDGET_UNIT`]s; what's queued holds its share until written.
    budget: Arc<Semaphore>,
    web: Arc<crate::web::Fill>,
    surveys: Arc<crate::surveys::Cache>,
}

/// An event, the spool segment holding it, and its request's share of the queue's budget.
struct Queued {
    event: NewEvent,
    segment: Option<u64>,
    _budget: Option<Arc<OwnedSemaphorePermit>>,
}

/// A write that waits its turn between event batches.
enum Write {
    /// A request's logs, of which the first `stored` records are written.
    Logs {
        rows: crate::logs::Rows,
        stored: usize,
    },
    Recording(Box<crate::replay::Snapshot>),
    DeleteRecordings(uuid::Uuid, Vec<String>),
    /// A batch of the project's logs from before `before_us`.
    ExpireLogs {
        project: uuid::Uuid,
        before_us: i64,
    },
    /// A batch of the project's recordings expired at `now_ms`.
    ExpireRecordings {
        project: uuid::Uuid,
        default_days: i64,
        now_ms: i64,
    },
    /// The next events of the definitions backfill.
    FillDefinitions,
    /// The next events of the web analytics fill.
    FillWeb(Option<crate::web::Run>),
    /// Experience continuity: `hash_key` for each flag of `flag_keys` the persons have none for.
    HashKeyOverrides {
        project: uuid::Uuid,
        persons: Vec<uuid::Uuid>,
        hash_key: String,
        flag_keys: Vec<String>,
    },
}

/// A write, the request waiting to hear it was stored and how many rows it deleted, and its share
/// of the queue's budget.
struct Job {
    write: Write,
    stored: oneshot::Sender<Result<u64, QueueFull>>,
    _budget: Option<OwnedSemaphorePermit>,
}

/// Requests waiting for the writer; more answer 503.
const WAITING_JOBS: usize = 64;

impl EventWriter {
    /// Starts the writer task with the queue in memory only. It ends once every `EventWriter`
    /// clone is dropped and the queue is empty.
    pub fn start(db: toasty::Db, capacity: usize) -> (Self, JoinHandle<()>) {
        Self::spawn(db, capacity, MAX_QUEUED_BYTES, None, FILL_RETRY)
    }

    /// Starts the writer task with every accepted event spooled in `dir` until stored.
    /// Store what a previous run left there with [`recover`] first.
    pub fn start_spooled(
        db: toasty::Db,
        capacity: usize,
        dir: &Path,
    ) -> std::io::Result<(Self, JoinHandle<()>)> {
        let spool = Arc::new(Mutex::new(Spool::open(dir)?));
        Ok(Self::spawn(
            db,
            capacity,
            MAX_QUEUED_BYTES,
            Some(spool),
            FILL_RETRY,
        ))
    }

    fn spawn(
        db: toasty::Db,
        capacity: usize,
        budget_bytes: usize,
        spool: Option<Arc<Mutex<Spool>>>,
        fill_retry: Duration,
    ) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let (jobs, job_receiver) = mpsc::channel(WAITING_JOBS);
        let web = Arc::new(crate::web::Fill::default());
        let surveys = Arc::new(crate::surveys::Cache::default());
        let task = tokio::spawn(run(
            db,
            receiver,
            job_receiver,
            spool.clone(),
            (web.clone(), surveys.clone()),
            fill_retry,
        ));
        let units = (budget_bytes / BUDGET_UNIT).clamp(1, Semaphore::MAX_PERMITS);
        (
            Self {
                sender,
                jobs,
                spool,
                budget: Arc::new(Semaphore::new(units)),
                web,
                surveys,
            },
            task,
        )
    }

    /// `bytes` of the queue's budget, or [`QueueFull`] when they aren't free now.
    fn reserve(&self, bytes: usize) -> Result<OwnedSemaphorePermit, QueueFull> {
        let total = (MAX_QUEUED_BYTES / BUDGET_UNIT).min(Semaphore::MAX_PERMITS);
        let units = bytes.div_ceil(BUDGET_UNIT).clamp(1, total);
        let units = u32::try_from(units).map_err(|_| QueueFull)?;
        self.budget
            .clone()
            .try_acquire_many_owned(units)
            .map_err(|_| QueueFull)
    }

    /// Queues all of `events` or none of them.
    pub fn try_send_all(&self, events: Vec<NewEvent>) -> Result<(), QueueFull> {
        if events.is_empty() {
            return Ok(());
        }
        let budget = Arc::new(self.reserve(events.iter().map(NewEvent::weight).sum())?);
        let lines = match self.spool {
            Some(_) => Some(Lines::new(&events).map_err(refuse)?),
            None => None,
        };
        // One lock over spooling and queueing, so the queue keeps the spool's order.
        let mut spool = self.spool.as_ref().map(|spool| lock(spool));
        let permits = self
            .sender
            .try_reserve_many(events.len())
            .map_err(|_| QueueFull)?;
        let segment = match spool.as_deref_mut().zip(lines.as_ref()) {
            Some((spool, lines)) => Some(spool.append(lines).map_err(refuse)?),
            None => None,
        };
        for (permit, event) in permits.zip(events) {
            permit.send(Queued {
                event,
                segment,
                _budget: Some(budget.clone()),
            });
        }
        Ok(())
    }

    /// Writes a request's logs between event batches and waits until they are stored.
    pub async fn store_logs(&self, rows: crate::logs::Rows) -> Result<(), QueueFull> {
        if rows.records.is_empty() {
            return Ok(());
        }
        let budget = self.reserve(rows.bytes)?;
        self.job(Write::Logs { rows, stored: 0 }, Some(budget))
            .await
            .map(drop)
    }

    /// Writes a recording's block between event batches and waits until it is stored.
    pub async fn store_recording(
        &self,
        snapshot: crate::replay::Snapshot,
    ) -> Result<(), QueueFull> {
        let bytes = BUDGET_UNIT + snapshot.block.len() + snapshot.summary.console_bytes();
        let budget = self.reserve(bytes)?;
        self.job(Write::Recording(Box::new(snapshot)), Some(budget))
            .await
            .map(drop)
    }

    /// Deletes recordings between event batches, so a delete never races a block being written.
    pub async fn delete_recordings(
        &self,
        project: uuid::Uuid,
        sessions: Vec<String>,
    ) -> Result<(), QueueFull> {
        if sessions.is_empty() {
            return Ok(());
        }
        self.job(Write::DeleteRecordings(project, sessions), None)
            .await
            .map(drop)
    }

    /// Deletes up to [`LOGS_BATCH`](crate::retention::LOGS_BATCH) of the project's logs from
    /// before `before_us`, oldest first; returns how many. Waits for room in the queue.
    pub async fn expire_logs(&self, project: uuid::Uuid, before_us: i64) -> Result<u64, QueueFull> {
        self.queued_job(Write::ExpireLogs { project, before_us })
            .await
    }

    /// Deletes up to [`RECORDINGS_BATCH`](crate::retention::RECORDINGS_BATCH) of the project's
    /// recordings expired at `now_ms`; returns how many. Waits for room in the queue.
    pub async fn expire_recordings(
        &self,
        project: uuid::Uuid,
        default_days: i64,
        now_ms: i64,
    ) -> Result<u64, QueueFull> {
        self.queued_job(Write::ExpireRecordings {
            project,
            default_days,
            now_ms,
        })
        .await
    }

    /// Adds the definitions of events stored before Oxtrail kept them, a few thousand events per turn of the
    /// writer, resuming where a previous run stopped; a failed step is tried again a minute later. Returns once done.
    pub async fn fill_definitions(&self) -> Result<u64, QueueFull> {
        self.queued_job(Write::FillDefinitions).await
    }

    /// Adds the web analytics rows of events stored without them, as [`fill_definitions`](Self::fill_definitions)
    /// adds definitions; web queries answer that they are being rebuilt until it is done.
    pub async fn fill_web(&self) -> Result<u64, QueueFull> {
        self.queued_job(Write::FillWeb(None)).await
    }

    /// Queues the hash key overrides a `/flags` request found missing and returns at once; a full queue drops
    /// them, and the next request asks again.
    pub fn store_hash_key_overrides(
        &self,
        project: uuid::Uuid,
        persons: Vec<uuid::Uuid>,
        hash_key: String,
        flag_keys: Vec<String>,
    ) -> Result<(), QueueFull> {
        let (stored, _) = oneshot::channel();
        let write = Write::HashKeyOverrides {
            project,
            persons,
            hash_key,
            flag_keys,
        };
        self.jobs
            .try_send(Job {
                write,
                stored,
                _budget: None,
            })
            .map_err(|_| QueueFull)
    }

    /// How far the web analytics fill is.
    pub fn web(&self) -> &crate::web::Fill {
        &self.web
    }

    /// The running surveys the SDKs fetch, which the writer forgets when a responses limit ends one.
    pub fn surveys(&self) -> Arc<crate::surveys::Cache> {
        self.surveys.clone()
    }

    async fn job(
        &self,
        write: Write,
        budget: Option<OwnedSemaphorePermit>,
    ) -> Result<u64, QueueFull> {
        let (stored, done) = oneshot::channel();
        self.jobs
            .try_send(Job {
                write,
                stored,
                _budget: budget,
            })
            .map_err(|_| QueueFull)?;
        done.await.unwrap_or(Err(QueueFull))
    }

    async fn queued_job(&self, write: Write) -> Result<u64, QueueFull> {
        let (stored, done) = oneshot::channel();
        self.jobs
            .send(Job {
                write,
                stored,
                _budget: None,
            })
            .await
            .map_err(|_| QueueFull)?;
        done.await.unwrap_or(Err(QueueFull))
    }
}

fn lock(spool: &Mutex<Spool>) -> std::sync::MutexGuard<'_, Spool> {
    spool.lock().unwrap_or_else(PoisonError::into_inner)
}

fn refuse(error: std::io::Error) -> QueueFull {
    tracing::error!(%error, "cannot write the spool; refusing events");
    QueueFull
}

/// Runs file work on the blocking pool, so no async worker waits for the disk; its panic resumes here.
async fn blocking<T: Send + 'static>(work: impl FnOnce() -> T + Send + 'static) -> T {
    match tokio::task::spawn_blocking(work).await {
        Ok(value) => value,
        Err(error) => std::panic::resume_unwind(error.into_panic()),
    }
}

/// Syncs all the spool wrote so far; the lock is held only to take and record it, so appends never wait for the disk.
async fn sync_spool(spool: &Mutex<Spool>) {
    let unsynced = lock(spool).unsynced();
    if unsynced.is_empty() {
        return;
    }
    let unsynced = blocking(move || {
        unsynced.sync();
        unsynced
    })
    .await;
    lock(spool).synced(&unsynced);
}

/// Deletes the segments [`Spool::finished`] returned, outside the spool's lock.
async fn delete_segments(finished: Vec<std::path::PathBuf>) {
    if !finished.is_empty() {
        blocking(move || spool::delete(&finished)).await;
    }
}

/// Stores the events a previous run spooled but may not have written, a segment at a time and a
/// few megabytes at a time, deleting each segment once stored. Stored events are skipped, so
/// their person changes don't apply twice.
pub async fn recover(db: &mut toasty::Db, dir: &Path) -> anyhow::Result<usize> {
    let mut recovered = 0;
    for path in spool::segments(dir)? {
        let mut chunk = Vec::new();
        let mut bytes = 0;
        for event in spool::read(&path)? {
            bytes += event.weight();
            chunk.push(event);
            if chunk.len() >= MAX_BATCH || bytes >= MAX_BATCH_BYTES {
                recovered += store_fresh(db, std::mem::take(&mut chunk)).await?;
                bytes = 0;
            }
        }
        recovered += store_fresh(db, chunk).await?;
        std::fs::remove_file(&path)?;
    }
    Ok(recovered)
}

/// Writes the events of `chunk` not stored yet, each uuid once; returns how many.
async fn store_fresh(db: &mut toasty::Db, chunk: Vec<NewEvent>) -> anyhow::Result<usize> {
    let mut seen = HashSet::new();
    let mut fresh = Vec::new();
    for event in chunk {
        if seen.insert(event.uuid)
            && Event::filter_by_uuid(event.uuid)
                .first()
                .exec(db)
                .await?
                .is_none()
        {
            fresh.push(Queued {
                event,
                segment: None,
                _budget: None,
            });
        }
    }
    if !fresh.is_empty() {
        // Nothing reads yet: `web::check` finds events stored without their rows.
        write_all(
            db,
            &fresh,
            &mut Known::default(),
            &crate::web::Fill::default(),
            &crate::surveys::Cache::default(),
        )
        .await?;
    }
    Ok(fresh.len())
}

/// How long a failed fill waits before it's tried again; web analytics answers 503 meanwhile.
const FILL_RETRY: Duration = Duration::from_secs(60);

/// A fill the writer advances one step per turn of [`run`].
struct Filling {
    write: Write,
    /// The callers waiting to hear it is done.
    callers: Vec<oneshot::Sender<Result<u64, QueueFull>>>,
    /// Started by the writer itself, so it runs until done whether or not anyone waits.
    own: bool,
    /// After a failed step: when it is tried again.
    retry_at: Option<tokio::time::Instant>,
}

impl Filling {
    fn wanted(&self) -> bool {
        self.own || self.callers.iter().any(|caller| !caller.is_closed())
    }

    fn name(&self) -> &'static str {
        match self.write {
            Write::FillWeb(_) => "web analytics",
            _ => "definitions",
        }
    }
}

/// The writer task's state.
struct Writer {
    db: toasty::Db,
    receiver: mpsc::Receiver<Queued>,
    spool: Option<Arc<Mutex<Spool>>>,
    web: Arc<crate::web::Fill>,
    surveys: Arc<crate::surveys::Cache>,
    known: Known,
    batch: Vec<Queued>,
    fills: VecDeque<Filling>,
    fill_retry: Duration,
}

/// Writes event batches in order and jobs between them and between a job's transactions; a fill advances one step per
/// turn, after the jobs and events waiting when its last step ended. A failed batch is retried with backoff, never
/// dropped; after [`ATTEMPTS`] it's written one event at a time.
async fn run(
    db: toasty::Db,
    receiver: mpsc::Receiver<Queued>,
    mut jobs: mpsc::Receiver<Job>,
    spool: Option<Arc<Mutex<Spool>>>,
    (web, surveys): (Arc<crate::web::Fill>, Arc<crate::surveys::Cache>),
    fill_retry: Duration,
) {
    let mut writer = Writer {
        db,
        receiver,
        spool,
        web,
        surveys,
        known: Known::default(),
        batch: Vec::with_capacity(MAX_BATCH),
        fills: VecDeque::new(),
        fill_retry,
    };
    // The jobs and events waiting when the last fill step ended: they go before the next step.
    let (mut owed_jobs, mut owed_events) = (0, 0);
    loop {
        writer.fills.retain(Filling::wanted);
        let now = tokio::time::Instant::now();
        let due = writer
            .fills
            .iter()
            .position(|fill| fill.retry_at.is_none_or(|at| at <= now));
        if due.is_none() || owed_jobs > 0 {
            if let Ok(job) = jobs.try_recv() {
                owed_jobs -= owed_jobs.min(1);
                owed_events -= owed_events.min(writer.job(job).await);
                continue;
            }
            owed_jobs = 0;
        }
        if due.is_none() || owed_events > 0 {
            let limit = if due.is_some() {
                owed_events.min(MAX_BATCH)
            } else {
                MAX_BATCH
            };
            let written = writer.write_waiting(limit).await;
            if written > 0 {
                owed_events -= owed_events.min(written);
                continue;
            }
            owed_events = 0;
        }
        if let Some(at) = due {
            // Shutting down doesn't wait for a fill.
            if writer.receiver.is_closed() && writer.receiver.is_empty() && jobs.is_empty() {
                break;
            }
            writer.step(at).await;
            (owed_jobs, owed_events) = (jobs.len(), writer.receiver.len());
            continue;
        }
        let retry = writer.fills.iter().filter_map(|fill| fill.retry_at).min();
        tokio::select! {
            biased;
            Some(job) = jobs.recv() => {
                writer.job(job).await;
            }
            count = writer.receiver.recv_many(&mut writer.batch, MAX_BATCH) => {
                if count == 0 {
                    break;
                }
                writer.write_batch().await;
            }
            () = tokio::time::sleep_until(retry.unwrap_or(now)), if retry.is_some() => {}
        }
    }
    if let Some(spool) = &writer.spool {
        let finished = {
            let mut spool = lock(spool);
            spool.close_current();
            spool.finished()
        };
        delete_segments(finished).await;
    }
}

impl Writer {
    /// Runs `job` to its end, writing the events waiting between its transactions and after it, or adds a fill to
    /// those advancing. Returns how many events it wrote.
    async fn job(&mut self, job: Job) -> usize {
        let Job {
            mut write,
            stored,
            _budget,
        } = job;
        if matches!(write, Write::FillDefinitions | Write::FillWeb(_)) {
            let kind = std::mem::discriminant(&write);
            match self
                .fills
                .iter_mut()
                .find(|fill| std::mem::discriminant(&fill.write) == kind)
            {
                Some(fill) => fill.callers.push(stored),
                None => self.fills.push_back(Filling {
                    write,
                    callers: vec![stored],
                    own: false,
                    retry_at: None,
                }),
            }
            return 0;
        }
        let mut written = 0;
        let result = loop {
            match write_step(&mut self.db, &mut write, &self.web).await {
                Ok(Some(count)) => break Ok(count),
                Ok(None) => written += self.write_waiting(MAX_BATCH).await,
                Err(full) => break Err(full),
            }
        };
        let _ = stored.send(result);
        written + self.write_waiting(MAX_BATCH).await
    }

    /// Writes up to `limit` of the events waiting; returns how many.
    async fn write_waiting(&mut self, limit: usize) -> usize {
        take_waiting(&mut self.receiver, &mut self.batch, limit);
        let count = self.batch.len();
        if count > 0 {
            self.write_batch().await;
        }
        count
    }

    async fn write_batch(&mut self) {
        let spool = self.spool.as_deref();
        let shared = (&*self.web, &*self.surveys);
        let failed = write_events(&mut self.db, &self.batch, spool, &mut self.known, shared).await;
        // Behind with no fill queued: a failed commit stored events without web rows, and its retry stored none.
        let unfilled = self.web.rebuilding().is_some()
            && !(self.fills.iter()).any(|fill| matches!(fill.write, Write::FillWeb(_)));
        if failed || unfilled {
            self.web_failed();
        }
        self.batch.clear();
    }

    /// Events were stored without their web rows: web analytics answers 503 until a fill adds them.
    fn web_failed(&mut self) {
        self.web.fall_behind();
        match self
            .fills
            .iter_mut()
            .find(|fill| matches!(fill.write, Write::FillWeb(_)))
        {
            Some(fill) => fill.own = true,
            None => self.fills.push_back(Filling {
                write: Write::FillWeb(None),
                callers: Vec::new(),
                own: true,
                retry_at: None,
            }),
        }
    }

    /// Runs the next step of the fill at `at` in [`Writer::fills`], then puts it last, or tells its callers it's done.
    async fn step(&mut self, at: usize) {
        let Some(mut fill) = self.fills.remove(at) else {
            return;
        };
        match write_step(&mut self.db, &mut fill.write, &self.web).await {
            Ok(Some(count)) => {
                for caller in fill.callers {
                    let _ = caller.send(Ok(count));
                }
            }
            Ok(None) => {
                fill.retry_at = None;
                self.fills.push_back(fill);
            }
            Err(QueueFull) => {
                tracing::error!(
                    fill = fill.name(),
                    retry_seconds = self.fill_retry.as_secs(),
                    "a fill failed; it's tried again"
                );
                fill.retry_at = Some(tokio::time::Instant::now() + self.fill_retry);
                self.fills.push_back(fill);
            }
        }
    }
}

/// Moves up to `limit` of the events already waiting into `batch`, at most [`MAX_BATCH`] in all.
fn take_waiting(receiver: &mut mpsc::Receiver<Queued>, batch: &mut Vec<Queued>, limit: usize) {
    let limit = limit.min(MAX_BATCH);
    while batch.len() < limit
        && let Ok(queued) = receiver.try_recv()
    {
        batch.push(queued);
    }
}

/// Writes `batch`; true when some of its events were stored without their web rows.
async fn write_events(
    db: &mut toasty::Db,
    batch: &[Queued],
    spool: Option<&Mutex<Spool>>,
    known: &mut Known,
    shared: Shared<'_>,
) -> bool {
    let mut segments: HashMap<u64, u64> = HashMap::new();
    for segment in batch.iter().filter_map(|queued| queued.segment) {
        *segments.entry(segment).or_default() += 1;
    }
    if let Some(spool) = spool {
        sync_spool(spool).await;
        debug_assert!(
            lock(spool).covers(&segments),
            "a batch is stored before its spool lines are synced"
        );
    }
    let (mut rest, mut web_failed, mut recorded) = (batch, false, Vec::new());
    while !rest.is_empty() {
        let mut bytes = 0;
        let size = rest
            .iter()
            .take_while(|queued| {
                bytes += queued.event.weight();
                bytes <= MAX_BATCH_BYTES
            })
            .count()
            .max(1);
        let (transaction, after) = rest.split_at(size);
        web_failed |= write_with_retries(db, transaction, known, shared, &mut recorded).await;
        rest = after;
    }
    store_records(db, &recorded).await;
    if let Some(spool) = spool {
        let finished = {
            let mut spool = lock(spool);
            for (segment, count) in segments {
                spool.stored(segment, count);
            }
            spool.finished()
        };
        delete_segments(finished).await;
    }
    web_failed
}

/// Tries of a job's transaction before the job is refused, so the SDK sends it again later.
const JOB_ATTEMPTS: u32 = 3;

/// Runs the next transaction of `write`: `Some(rows deleted)` once it's all done, `None` while
/// more remain.
async fn write_step(
    db: &mut toasty::Db,
    write: &mut Write,
    web: &crate::web::Fill,
) -> Result<Option<u64>, QueueFull> {
    let mut delay = Duration::from_millis(100);
    for attempt in 1..=JOB_ATTEMPTS {
        let result = match write {
            Write::Logs { rows, stored } => crate::logs::store(db, rows, stored)
                .await
                .map(|done| done.then_some(0)),
            Write::Recording(snapshot) => {
                crate::replay::store(db, snapshot).await.map(|()| Some(0))
            }
            Write::DeleteRecordings(project, sessions) => {
                crate::replay::delete(db, *project, sessions)
                    .await
                    .map(|()| Some(sessions.len() as u64))
            }
            Write::ExpireLogs { project, before_us } => {
                crate::logs::expire(db, *project, *before_us, crate::retention::LOGS_BATCH)
                    .await
                    .map(Some)
            }
            Write::ExpireRecordings {
                project,
                default_days,
                now_ms,
            } => crate::replay::expire(
                db,
                *project,
                *default_days,
                *now_ms,
                crate::retention::RECORDINGS_BATCH,
            )
            .await
            .map(Some),
            Write::FillDefinitions => crate::definitions::fill_step(db).await,
            Write::FillWeb(run) => crate::web::fill_step(db, run, web).await,
            Write::HashKeyOverrides {
                project,
                persons,
                hash_key,
                flag_keys,
            } => crate::flags::continuity::store(db, *project, persons, hash_key, flag_keys)
                .await
                .map(|()| Some(0)),
        };
        match result {
            Ok(done) => return Ok(done),
            Err(error) => {
                tracing::error!(%error, attempt, "a writer job failed");
                if attempt < JOB_ATTEMPTS {
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
            }
        }
    }
    Err(QueueFull)
}

/// Tries of a whole batch before it's written event by event.
const ATTEMPTS: u32 = 10;

/// Writes `batch`, adding its stored events with frame records to `recorded`; true when some of its events were
/// stored without their web rows.
async fn write_with_retries<'a>(
    db: &mut toasty::Db,
    batch: &'a [Queued],
    known: &mut Known,
    shared: Shared<'_>,
    recorded: &mut Vec<&'a Queued>,
) -> bool {
    let (mut rest, mut web_failed) = (batch, false);
    let mut delay = Duration::from_millis(100);
    let mut attempt = 1;
    while !rest.is_empty() && attempt <= ATTEMPTS {
        match write(db, rest, known, shared).await {
            Ok(written) => {
                recorded.extend(written.records.iter().map(|&index| &rest[index]));
                rest = &rest[written.events..];
                web_failed |= written.web_failed;
            }
            Err(error) => {
                tracing::error!(%error, attempt, count = rest.len(), "batch write failed; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
                attempt += 1;
            }
        }
    }
    for queued in rest {
        match write(db, std::slice::from_ref(queued), known, shared).await {
            Ok(written) => {
                recorded.extend(written.records.iter().map(|_| queued));
                web_failed |= written.web_failed;
            }
            Err(error) => {
                tracing::error!(%error, uuid = %queued.event.uuid, "event lost: it can't be written");
            }
        }
    }
    web_failed
}

/// Writes all of `batch`, in as many transactions as [`write`] needs.
async fn write_all(
    db: &mut toasty::Db,
    batch: &[Queued],
    known: &mut Known,
    web: &crate::web::Fill,
    surveys: &crate::surveys::Cache,
) -> toasty::Result<()> {
    let (mut rest, mut recorded) = (batch, Vec::new());
    while !rest.is_empty() {
        let written = write(db, rest, known, (web, surveys)).await?;
        recorded.extend(written.records.iter().map(|&index| &rest[index]));
        rest = &rest[written.events..];
    }
    store_records(db, &recorded).await;
    Ok(())
}

/// Frame records one transaction of [`store_records`] writes.
const RECORDS_PER_TRANSACTION: usize = 1_000;

/// Writes the frame records of `events`, which are stored, in transactions of their own: each (project, raw id)
/// once, the last event's kept, in key order. Records that fail [`JOB_ATTEMPTS`] times are dropped and logged.
async fn store_records(db: &mut toasty::Db, events: &[&Queued]) {
    let mut records = std::collections::BTreeMap::new();
    for queued in events {
        let project = queued.event.project_id;
        for record in queued.event.exception.iter().flat_map(|step| &step.frames) {
            records.insert((project, record.raw_id.as_str()), record);
        }
    }
    let records: Vec<_> = records.into_iter().collect();
    for chunk in records.chunks(RECORDS_PER_TRANSACTION) {
        let mut delay = Duration::from_millis(100);
        for attempt in 1..=JOB_ATTEMPTS {
            match store_record_chunk(db, chunk).await {
                Ok(()) => break,
                Err(error) if attempt < JOB_ATTEMPTS => {
                    tracing::warn!(%error, attempt, "storing resolved frames failed; retrying");
                    tokio::time::sleep(delay).await;
                    delay *= 2;
                }
                Err(error) => {
                    tracing::error!(%error, lost = chunk.len(), "resolved frames lost: they can't be written");
                }
            }
        }
    }
}

type RecordKey<'a> = (uuid::Uuid, &'a str);

async fn store_record_chunk(
    db: &mut toasty::Db,
    chunk: &[(RecordKey<'_>, &crate::errors::frames::FrameRecord)],
) -> toasty::Result<()> {
    let mut tx = db.transaction().await?;
    let now = crate::clock::now_ms();
    for project_records in chunk.chunk_by(|((left, _), _), ((right, _), _)| left == right) {
        let project = project_records[0].0.0;
        let records: Vec<_> = project_records.iter().map(|(_, record)| *record).collect();
        crate::errors::frames::store(&mut tx, project, &records, now).await?;
    }
    tx.commit().await
}

/// How many uuids one lookup of [`Repeats`] asks for.
const REPEATS_PER_LOOKUP: usize = 100;

/// The uuids of a batch already stored, looked up [`REPEATS_PER_LOOKUP`] events at a time as [`write`] reaches them.
#[derive(Default)]
struct Repeats {
    looked_up: usize,
    uuids: HashSet<uuid::Uuid>,
}

impl Repeats {
    /// Whether `batch[index]`'s uuid is stored, before this transaction or earlier in it.
    async fn stored(
        &mut self,
        executor: &mut dyn toasty::Executor,
        batch: &[Queued],
        index: usize,
    ) -> toasty::Result<bool> {
        if index >= self.looked_up {
            let chunk = &batch[index..batch.len().min(index + REPEATS_PER_LOOKUP)];
            let marks = vec!["?"; chunk.len()].join(", ");
            let mut query =
                toasty::sql::query(format!("SELECT uuid FROM events WHERE uuid IN ({marks})"))
                    .column_types([toasty::stmt::Type::Bytes]);
            for queued in chunk {
                query = query.bind(queued.event.uuid.as_bytes().to_vec());
            }
            for row in query.exec(executor).await? {
                if let toasty::stmt::Value::Record(record) = row
                    && let [toasty::stmt::Value::Bytes(id)] = record.fields.as_slice()
                    && let Ok(id) = uuid::Uuid::from_slice(id)
                {
                    self.uuids.insert(id);
                }
            }
            self.looked_up = index + chunk.len();
        }
        Ok(self.uuids.contains(&batch[index].event.uuid))
    }
}

/// What readers keep that the writer changes: the web tables' fill, and the running surveys.
type Shared<'a> = (&'a crate::web::Fill, &'a crate::surveys::Cache);

/// What one transaction of [`write`] stored.
struct Written {
    /// How many of the batch's first events, at least one.
    events: usize,
    /// Its web rows failed, so the events were stored without them.
    web_failed: bool,
    /// The positions of the events it stored that carry frame records.
    records: Vec<usize>,
}

/// Writes the first events of `batch` and what they add to the definitions in one transaction, which ends
/// once the events and the person and group properties read and written pass [`MAX_BATCH_BYTES`].
async fn write(
    db: &mut toasty::Db,
    batch: &[Queued],
    known: &mut Known,
    (web_fill, surveys): Shared<'_>,
) -> toasty::Result<Written> {
    let mut tx = db.transaction().await?;
    let before = crate::web::last_rowid(&mut tx).await?;
    let mut web = crate::web::Batch::default();
    let mut inserted = false;
    let mut sightings = Sightings::default();
    let mut types = crate::groups::Types::default();
    let mut groups = crate::groups::Groups::default();
    let mut seen = Vec::new();
    let mut calls = crate::flags::calls::Calls::default();
    let mut bytes = 0;
    let mut written = 0;
    let mut repeats = Repeats::default();
    let mut records = Vec::new();
    for (index, Queued { event, .. }) in batch.iter().enumerate() {
        if written > 0 && bytes + groups.bytes() > MAX_BATCH_BYTES {
            break;
        }
        written += 1;
        bytes += event.weight();
        // A repeated uuid is dropped before its person, group and issue changes, as PostHog drops it before ingestion.
        if repeats.stored(&mut tx, batch, index).await? {
            continue;
        }
        let mut properties = std::borrow::Cow::Borrowed(event.properties.as_str());
        match &event.person {
            PersonStep::Drop => continue,
            PersonStep::Personless => {}
            PersonStep::Process(ops) => {
                // A savepoint, so a failed person update loses only itself, never the event.
                let mut savepoint = tx.transaction().await?;
                let event_ref = EventRef {
                    project_id: event.project_id,
                    distinct_id: &event.distinct_id,
                    timestamp_ms: event.timestamp_ms,
                    uuid: event.uuid,
                };
                match store::apply(&mut savepoint, &event_ref, ops).await {
                    Ok(person_bytes) => {
                        savepoint.commit().await?;
                        bytes += person_bytes;
                    }
                    Err(error) => {
                        tracing::error!(%error, uuid = %event.uuid, "person update failed");
                        savepoint.rollback().await?;
                    }
                }
                if crate::groups::touches(&event.event, &event.properties)
                    && let Some(changed) =
                        group_step(&mut tx, &mut types, &mut groups, &mut sightings, event).await?
                {
                    properties = std::borrow::Cow::Owned(changed);
                }
            }
        }
        if let Some(step) = &event.exception {
            let mut savepoint = tx.transaction().await?;
            let now = crate::clock::now_ms();
            let earlier = match crate::errors::formulas::choose(
                &mut savepoint,
                event.project_id,
                step,
            )
            .await
            {
                Ok(earlier) => earlier,
                Err(error) => {
                    tracing::warn!(%error, uuid = %event.uuid, "looking up earlier fingerprints failed");
                    None
                }
            };
            let chosen = earlier
                .as_deref()
                .map(|earlier| step.with_fingerprint(earlier));
            match crate::errors::store::link(
                &mut savepoint,
                event.project_id,
                chosen.as_ref().unwrap_or(step),
                event.timestamp_ms,
                now,
            )
            .await
            {
                Ok(Linked::Suppressed) => {
                    savepoint.commit().await?;
                    continue;
                }
                Ok(Linked::Issue(issue)) => {
                    savepoint.commit().await?;
                    properties = std::borrow::Cow::Owned(with_issue(&properties, issue, earlier));
                }
                Err(error) => {
                    tracing::error!(%error, uuid = %event.uuid, "linking an exception to its issue failed");
                    savepoint.rollback().await?;
                }
            }
        }
        let stored = Event::upsert_by_uuid(event.uuid)
            .project_id(event.project_id)
            .event(&event.event)
            .distinct_id(&event.distinct_id)
            .timestamp_ms(event.timestamp_ms)
            .received_at_ms(event.received_at_ms)
            .properties(properties.as_ref())
            .ip(event.ip.clone())
            .or_ignore()
            .exec(&mut tx)
            .await?;
        // Only the copy stored now reaches the web tables: a repeated uuid changes nothing there.
        if stored.is_some() {
            repeats.uuids.insert(event.uuid);
            inserted = true;
            if event
                .exception
                .as_ref()
                .is_some_and(|step| !step.frames.is_empty())
            {
                records.push(index);
            }
            if let Some(facts) = crate::web::WebEvent::read(
                event.project_id,
                event.uuid,
                &event.event,
                &event.distinct_id,
                event.timestamp_ms,
                &properties,
            ) {
                bytes += web.add(facts);
            }
            if let Some(row) = crate::surveys::Seen::read(
                event.project_id,
                event.uuid,
                &event.event,
                &event.distinct_id,
                event.timestamp_ms,
                &properties,
            ) {
                bytes += row.weight();
                seen.push(row);
            }
            if event.event == crate::flags::calls::CALLED {
                bytes += calls.add(event.project_id, event.timestamp_ms, &properties);
            }
        }
        sightings.add(
            event.project_id,
            &event.event,
            &properties,
            event.received_at_ms,
        );
    }
    // A savepoint, so failed group writes never cost the events.
    let mut savepoint = tx.transaction().await?;
    match groups.flush(&mut savepoint).await {
        Ok(()) => savepoint.commit().await?,
        Err(error) => {
            tracing::error!(%error, "group update failed");
            savepoint.rollback().await?;
        }
    }
    let mut behind = None;
    if inserted {
        // A savepoint, so failed web rows never cost the events; a fill adds them.
        let mut savepoint = tx.transaction().await?;
        match crate::web::store_new(&mut savepoint, &web, before).await {
            Ok(()) => savepoint.commit().await?,
            Err(error) => {
                tracing::error!(%error, "storing web analytics rows failed");
                // Queries stop reading the web tables before the events without their rows commit.
                behind = Some(web_fill.falling_behind());
                savepoint.rollback().await?;
            }
        }
    }
    let mut ended = Vec::new();
    if !seen.is_empty() {
        // A savepoint, so failed survey rows never cost the events.
        let mut savepoint = tx.transaction().await?;
        match crate::surveys::store(&mut savepoint, &seen, crate::clock::now_ms()).await {
            Ok(changed) => {
                savepoint.commit().await?;
                ended = changed;
            }
            Err(error) => {
                let ids: std::collections::BTreeSet<_> =
                    seen.iter().map(|row| row.survey_id).collect();
                tracing::error!(%error, lost = seen.len(), surveys = ?ids, "storing survey rows failed");
                savepoint.rollback().await?;
            }
        }
    }
    if !calls.is_empty() {
        // A savepoint, so failed counts never cost the events.
        let mut savepoint = tx.transaction().await?;
        match crate::flags::calls::store(&mut savepoint, &calls).await {
            Ok(()) => savepoint.commit().await?,
            Err(error) => {
                tracing::error!(%error, lost = calls.len(), "counting flag calls failed");
                savepoint.rollback().await?;
            }
        }
    }
    let unknown = known.unknown(sightings);
    let mut stored = false;
    if !unknown.is_empty() {
        // A savepoint, so a failed definitions update never costs the events.
        let mut savepoint = tx.transaction().await?;
        match crate::definitions::store(&mut savepoint, &unknown).await {
            Ok(()) => {
                savepoint.commit().await?;
                stored = true;
            }
            Err(error) => {
                tracing::error!(%error, "storing event and property definitions failed");
                savepoint.rollback().await?;
            }
        }
    }
    // Before the commit: one that errs may still have stored the events, so the fill stays behind until it runs.
    let web_failed = behind.is_some();
    if let Some(behind) = behind {
        behind.committed();
    }
    tx.commit().await?;
    if stored {
        known.remember(&unknown);
    }
    for project in ended {
        surveys.forget(project);
    }
    Ok(Written {
        events: written,
        web_failed,
        records,
    })
}

/// The group step in a savepoint, so a failed group update loses only itself, never the event.
async fn group_step(
    tx: &mut toasty::Transaction<'_>,
    types: &mut crate::groups::Types,
    groups: &mut crate::groups::Groups,
    sightings: &mut Sightings,
    event: &NewEvent,
) -> toasty::Result<Option<String>> {
    let mut savepoint = tx.transaction().await?;
    let stored = crate::groups::Stored {
        project_id: event.project_id,
        event: &event.event,
        properties: &event.properties,
        timestamp_ms: event.timestamp_ms,
    };
    let now = crate::clock::now_ms();
    match crate::groups::apply(&mut savepoint, types, groups, sightings, &stored, now).await {
        Ok(changed) => {
            savepoint.commit().await?;
            Ok(changed)
        }
        Err(error) => {
            tracing::error!(%error, uuid = %event.uuid, "group update failed");
            savepoint.rollback().await?;
            types.forget(event.project_id);
            Ok(None)
        }
    }
}

/// The event's properties with `$exception_issue_id` set, as cymbal writes it back, and the earlier
/// formula's fingerprint when that is what found the issue.
fn with_issue(properties: &str, issue: uuid::Uuid, fingerprint: Option<String>) -> String {
    let mut object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(properties).unwrap_or_default();
    object.insert(
        "$exception_issue_id".into(),
        serde_json::Value::String(issue.to_string()),
    );
    if let Some(fingerprint) = fingerprint {
        object.insert(
            "$exception_fingerprint".into(),
            serde_json::Value::String(fingerprint),
        );
    }
    serde_json::Value::Object(object).to_string()
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::{AtomicBool, Ordering};

    use super::*;
    use crate::logs::Rows;
    use crate::models::{LogRecord, Person, PersonDistinctId, Project};

    fn log_row() -> LogRecord {
        LogRecord {
            uuid: uuid::Uuid::now_v7(),
            project_id: uuid::Uuid::nil(),
            timestamp_us: 0,
            observed_us: 0,
            body: "line".into(),
            severity_text: "info".into(),
            severity_number: 9,
            service_name: String::new(),
            attributes: "{}".into(),
            resource_attributes: String::new(),
            resource_fingerprint: String::new(),
            instrumentation_scope: String::new(),
            event_name: String::new(),
            trace_id: String::new(),
            span_id: String::new(),
        }
    }

    fn logs(count: usize) -> Rows {
        Rows {
            records: (0..count).map(|_| log_row()).collect(),
            resources: Vec::new(),
            bytes: count * 256,
        }
    }

    fn pageview(properties: String) -> NewEvent {
        NewEvent {
            uuid: uuid::Uuid::now_v7(),
            project_id: uuid::Uuid::nil(),
            event: "$pageview".into(),
            distinct_id: "d".into(),
            timestamp_ms: 0,
            received_at_ms: 0,
            properties,
            ip: None,
            person: PersonStep::Personless,
            exception: None,
        }
    }

    async fn count(db: &toasty::Db, table: &str) -> i64 {
        let rows = toasty::sql::query(format!("SELECT CAST(count(*) AS INTEGER) FROM {table}"))
            .column_types([toasty::stmt::Type::I64])
            .exec(&mut db.clone())
            .await
            .unwrap();
        match &rows[0] {
            toasty::stmt::Value::Record(record) => match record.fields[0] {
                toasty::stmt::Value::I64(count) => count,
                _ => 0,
            },
            _ => 0,
        }
    }

    #[tokio::test]
    async fn jobs_without_pause_leave_events_their_turn() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let (writer, _task) = EventWriter::start(db.clone(), 10);
        let stop = Arc::new(AtomicBool::new(false));
        let mut senders = Vec::new();
        for _ in 0..4 {
            let (writer, stop) = (writer.clone(), stop.clone());
            senders.push(tokio::spawn(async move {
                while !stop.load(Ordering::Relaxed) {
                    let _ = writer.store_logs(logs(1)).await;
                }
            }));
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
        let event = pageview("{}".into());
        let uuid = event.uuid;
        writer.try_send_all(vec![event]).unwrap();
        let stored = tokio::time::timeout(Duration::from_secs(5), async {
            while Event::filter_by_uuid(uuid)
                .first()
                .exec(&mut db.clone())
                .await
                .unwrap()
                .is_none()
            {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await;
        stop.store(true, Ordering::Relaxed);
        for sender in senders {
            sender.await.unwrap();
        }
        assert!(stored.is_ok(), "the event waited behind the jobs");
    }

    /// The review's stall: one big log request held the database, and every other write failed.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_big_log_job_lets_other_writes_in() {
        let dir = std::env::temp_dir().join(format!("oxtrail-writer-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("turso:{}", dir.join("oxtrail.db").display());
        let db = crate::db::open(&url).await.unwrap();
        let (writer, _task) = EventWriter::start(db.clone(), 10);
        let job = tokio::spawn({
            let writer = writer.clone();
            async move { writer.store_logs(logs(20_000)).await }
        });
        tokio::time::timeout(Duration::from_secs(60), async {
            while count(&db, "log_records").await == 0 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no log transaction committed");
        let event = pageview("{}".into());
        let uuid = event.uuid;
        writer.try_send_all(vec![event]).unwrap();
        toasty::create!(Project {
            name: "Shop".to_owned(),
            api_token: "phc_shop".to_owned(),
            created_at_ms: 0,
            number: 1,
        })
        .exec(&mut db.clone())
        .await
        .unwrap();
        while Event::filter_by_uuid(uuid)
            .first()
            .exec(&mut db.clone())
            .await
            .unwrap()
            .is_none()
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert!(
            !job.is_finished(),
            "the write and the event waited for the whole job"
        );
        job.await.unwrap().unwrap();
        assert_eq!(count(&db, "log_records").await, 20_000);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn queued(event: &str, distinct_id: &str, properties: serde_json::Value) -> Queued {
        let mut properties = properties.as_object().cloned().unwrap_or_default();
        let person = crate::persons::prepare(event, &mut properties);
        Queued {
            event: NewEvent {
                event: event.into(),
                distinct_id: distinct_id.into(),
                person,
                ..pageview(serde_json::Value::Object(properties).to_string())
            },
            segment: None,
            _budget: None,
        }
    }

    /// Writes `batch` as the writer does; returns how many events each transaction took.
    async fn transactions(db: &mut toasty::Db, batch: &[Queued]) -> Vec<usize> {
        let (mut rest, mut sizes) = (batch, Vec::new());
        while !rest.is_empty() {
            let written = write(
                db,
                rest,
                &mut Known::default(),
                (
                    &crate::web::Fill::default(),
                    &crate::surveys::Cache::default(),
                ),
            )
            .await
            .unwrap()
            .events;
            sizes.push(written);
            rest = &rest[written..];
        }
        sizes
    }

    /// The review's amplification: small events that each rewrite a large group or person.
    #[tokio::test]
    async fn a_transaction_ends_once_the_properties_it_rewrites_pass_its_bound() {
        let mut db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::nil();
        let large: serde_json::Map<String, serde_json::Value> =
            [("blob".to_owned(), "x".repeat(600_000).into())]
                .into_iter()
                .collect();
        toasty::sql::statement(
            "INSERT INTO group_types (project_id, group_type_index, group_type, created_at_ms) \
             VALUES (?1, 0, 'company', 0)",
        )
        .bind(project.as_bytes().to_vec())
        .exec(&mut db)
        .await
        .unwrap();
        for at in 0..20 {
            let key = format!("g{at}");
            crate::groups::insert(&mut db, project, 0, &key, &large, 0)
                .await
                .unwrap();
        }
        let identify = |at: usize| {
            queued(
                "$groupidentify",
                "d",
                serde_json::json!({ "$group_type": "company", "$group_key": format!("g{at}"),
                    "$group_set": { "n": at } }),
            )
        };
        let batch: Vec<Queued> = (0..20).map(identify).collect();
        let sizes = transactions(&mut db, &batch).await;
        assert!(sizes.len() > 1, "{sizes:?}");
        assert!(sizes.iter().all(|size| *size <= 14), "{sizes:?}");
        for at in 0..20 {
            let group = crate::groups::find(&mut db, project, 0, &format!("g{at}"))
                .await
                .unwrap()
                .unwrap();
            assert_eq!(group.properties["n"], at, "g{at}");
        }

        // Many changes to one group in a transaction cost one read and one write of it.
        let batch: Vec<Queued> = (0..200).map(|_| identify(0)).collect();
        assert_eq!(transactions(&mut db, &batch).await, [200]);

        let large = serde_json::Value::Object(large).to_string();
        for at in 0..20 {
            let distinct_id = format!("p{at}");
            let person = toasty::create!(Person {
                id: crate::persons::store::person_id(project, &distinct_id),
                project_id: project,
                properties: large.clone(),
                is_identified: false,
                created_at_ms: 0,
            })
            .exec(&mut db)
            .await
            .unwrap();
            toasty::create!(PersonDistinctId {
                project_id: project,
                distinct_id: distinct_id,
                person_id: person.id,
            })
            .exec(&mut db)
            .await
            .unwrap();
        }
        let batch: Vec<Queued> = (0..20)
            .map(|at| {
                queued(
                    "$set",
                    &format!("p{at}"),
                    serde_json::json!({ "$set": { "n": at } }),
                )
            })
            .collect();
        let sizes = transactions(&mut db, &batch).await;
        assert!(sizes.len() > 1, "{sizes:?}");
        assert!(sizes.iter().all(|size| *size <= 14), "{sizes:?}");
    }

    /// A repeated uuid is dropped with its person and group changes, within a batch and in a later one.
    #[tokio::test]
    async fn a_repeated_uuid_changes_no_person_or_group() {
        let mut db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::nil();
        toasty::sql::statement(
            "INSERT INTO group_types (project_id, group_type_index, group_type, created_at_ms) \
             VALUES (?1, 0, 'company', 0)",
        )
        .bind(project.as_bytes().to_vec())
        .exec(&mut db)
        .await
        .unwrap();
        let with = |mut queued: Queued, uuid| {
            queued.event.uuid = uuid;
            queued
        };
        let set = |plan: &str, uuid| {
            with(
                queued("$set", "p", serde_json::json!({ "$set": { "plan": plan } })),
                uuid,
            )
        };
        let group = |plan: &str, uuid| {
            let properties = serde_json::json!({ "$group_type": "company", "$group_key": "g",
                "$group_set": { "plan": plan } });
            with(queued("$groupidentify", "p", properties), uuid)
        };
        let (person, company) = (uuid::Uuid::now_v7(), uuid::Uuid::now_v7());
        let plans = async |db: &mut toasty::Db| {
            let person = crate::persons::store::find(db, project, "p")
                .await
                .unwrap()
                .unwrap();
            let person: serde_json::Value = serde_json::from_str(&person.properties).unwrap();
            let group = crate::groups::find(db, project, 0, "g")
                .await
                .unwrap()
                .unwrap();
            (person["plan"].clone(), group.properties["plan"].clone())
        };
        let batch = [
            set("free", person),
            set("pro", person),
            group("free", company),
            group("pro", company),
        ];
        assert_eq!(transactions(&mut db, &batch).await, [4]);
        assert_eq!(plans(&mut db).await, ("free".into(), "free".into()));
        transactions(&mut db, &[set("team", person), group("team", company)]).await;
        assert_eq!(plans(&mut db).await, ("free".into(), "free".into()));
        assert_eq!(count(&db, "events").await, 2);
    }

    /// Frame records follow only the events stored: never a repeated uuid's, a suppressed issue's or a dropped
    /// person's; each raw id once, the last event's kept, past one transaction of them; recovery writes them too.
    #[tokio::test]
    async fn frame_records_follow_only_the_events_stored() {
        use crate::errors::frames::FrameRecord;
        let mut db = crate::db::open("turso::memory:").await.unwrap();
        let record = |raw_id: String, contents: &str| FrameRecord {
            raw_id,
            symbol_set_id: None,
            contents: contents.into(),
            resolved: true,
            context: None,
        };
        let exception = |fingerprint: &str, records: Vec<FrameRecord>| {
            let mut queued = queued("$exception", "d", serde_json::json!({}));
            queued.event.exception = Some(ExceptionStep {
                fingerprint: fingerprint.into(),
                name: "Error".into(),
                description: String::new(),
                severity: None,
                release: None,
                frames: records,
                earlier: Vec::new(),
            });
            queued
        };
        let one = |fingerprint: &str, raw_id: &str, contents: &str| {
            exception(fingerprint, vec![record(raw_id.into(), contents)])
        };
        let suppressed = exception("fp-suppressed", Vec::new());
        transactions(&mut db, std::slice::from_ref(&suppressed)).await;
        sql(&db, "UPDATE error_issues SET status = 'suppressed'").await;

        let first = one("fp-a", "r-1", "a");
        let mut repeated = exception(
            "fp-a",
            vec![record("r-2".into(), "b"), record("r-1".into(), "b")],
        );
        repeated.event.uuid = first.event.uuid;
        let mut dropped = one("fp-a", "r-4", "d");
        dropped.event.person = PersonStep::Drop;
        let many = exception(
            "fp-b",
            (0..1_100)
                .map(|at| record(format!("s-{at:04}"), "e"))
                .collect(),
        );
        let batch = [
            first,
            repeated,
            one("fp-suppressed", "r-3", "c"),
            dropped,
            many,
            one("fp-c", "s-0007", "f"),
        ];
        let shared = (
            &crate::web::Fill::default(),
            &crate::surveys::Cache::default(),
        );
        assert!(!write_events(&mut db, &batch, None, &mut Known::default(), shared).await);
        let kept = async |db: &toasty::Db| {
            let rows = toasty::sql::query(
                "SELECT raw_id, contents FROM error_stack_frames ORDER BY raw_id",
            )
            .column_types([toasty::stmt::Type::String, toasty::stmt::Type::String])
            .exec(&mut db.clone())
            .await
            .unwrap();
            rows.into_iter()
                .filter_map(|row| match row {
                    toasty::stmt::Value::Record(record) => match record.fields.as_slice() {
                        [
                            toasty::stmt::Value::String(id),
                            toasty::stmt::Value::String(contents),
                        ] => Some((id.clone(), contents.clone())),
                        _ => None,
                    },
                    _ => None,
                })
                .collect::<Vec<_>>()
        };
        let rows = kept(&db).await;
        assert_eq!(rows.len(), 1_101);
        assert_eq!(rows[0], ("r-1".to_owned(), "a".to_owned()));
        assert_eq!(rows[8], ("s-0007".to_owned(), "f".to_owned()));
        assert_eq!(count(&db, "events").await, 4);

        let mut again = one("fp-a", "r-5", "g");
        again.event.uuid = batch[0].event.uuid;
        let recovered = one("fp-d", "r-6", "h");
        write_all(
            &mut db,
            &[again, recovered],
            &mut Known::default(),
            shared.0,
            shared.1,
        )
        .await
        .unwrap();
        let ids: Vec<String> = kept(&db).await.into_iter().map(|(id, _)| id).collect();
        assert_eq!(ids.len(), 1_102);
        assert!(ids.contains(&"r-6".to_owned()) && !ids.contains(&"r-5".to_owned()));
    }

    #[tokio::test]
    async fn a_recordings_console_lines_count_against_the_budget() {
        let mut db = crate::db::open("turso::memory:").await.unwrap();
        let (writer, _task) = EventWriter::spawn(db.clone(), 10, 2 * 1024 * 1024, None, FILL_RETRY);
        // An open transaction stalls the writer, so the reservation is still held when checked.
        let tx = db.transaction().await.unwrap();
        let line = crate::replay::ConsoleLine {
            timestamp_ms: 0,
            level: "info",
            message: "x".repeat(crate::replay::CONSOLE_MESSAGE_BYTES),
        };
        let snapshot = || crate::replay::Snapshot {
            project_id: uuid::Uuid::nil(),
            session_id: "s".into(),
            distinct_id: "d".into(),
            source: "web".into(),
            library: None,
            received_ms: 0,
            retention_days: 30,
            summary: crate::replay::Summary {
                event_count: 1,
                console_lines: vec![line.clone(); 100],
                ..Default::default()
            },
            block: vec![0; 10],
        };
        let (one, two) = (snapshot(), snapshot());
        let first = tokio::spawn({
            let writer = writer.clone();
            async move { writer.store_recording(one).await }
        });
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert_eq!(writer.store_recording(two).await, Err(QueueFull));
        tx.commit().await.unwrap();
        assert_eq!(first.await.unwrap(), Ok(()));
    }

    #[tokio::test]
    async fn the_queue_is_bounded_by_bytes() {
        let mut db = crate::db::open("turso::memory:").await.unwrap();
        let (writer, task) = EventWriter::spawn(db.clone(), 1_000, 100 * 1024, None, FILL_RETRY);
        // An open transaction stalls the writer, as a long job did.
        let tx = db.transaction().await.unwrap();
        let properties = format!("{{\"blob\":\"{}\"}}", "x".repeat(10_000));
        let mut queued = 0;
        while writer
            .try_send_all(vec![pageview(properties.clone())])
            .is_ok()
        {
            queued += 1;
            assert!(queued < 100, "the queue took more than its bytes");
        }
        assert!((4..=5).contains(&queued), "{queued} events queued");
        tx.commit().await.unwrap();
        drop(writer);
        task.await.unwrap();
        assert_eq!(Event::all().exec(&mut db).await.unwrap().len(), queued);
    }

    async fn sql(db: &toasty::Db, statement: &str) {
        toasty::sql::statement(statement)
            .exec(&mut db.clone())
            .await
            .unwrap();
    }

    /// Waits until `table` holds `rows` rows.
    async fn rows(db: &toasty::Db, table: &str, rows: i64) {
        tokio::time::timeout(Duration::from_secs(60), async {
            while count(db, table).await != rows {
                tokio::time::sleep(Duration::from_millis(2)).await;
            }
        })
        .await
        .unwrap_or_else(|_| panic!("{table} never held {rows} rows"));
    }

    fn view(session: usize, path: usize) -> NewEvent {
        pageview(
            serde_json::json!({ "$session_id": format!("s{session}"), "$pathname": format!("/{path}") })
                .to_string(),
        )
    }

    fn recording() -> crate::replay::Snapshot {
        crate::replay::Snapshot {
            project_id: uuid::Uuid::nil(),
            session_id: "s".into(),
            distinct_id: "d".into(),
            source: "web".into(),
            library: None,
            received_ms: 0,
            retention_days: 30,
            summary: crate::replay::Summary {
                event_count: 1,
                ..Default::default()
            },
            block: vec![0; 10],
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn jobs_go_between_the_steps_of_a_fill() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let (writer, task) = EventWriter::start(db.clone(), 10_000);
        writer
            .try_send_all((0..10_000).map(|n| view(n % 50, n % 9)).collect())
            .unwrap();
        rows(&db, "events", 10_000).await;
        // As on the first start with web tables: five fill steps of 2,000 events.
        let forget = async |writer: &EventWriter| {
            sql(&db, "DELETE FROM web_views").await;
            sql(&db, "DELETE FROM web_sessions").await;
            sql(&db, "DELETE FROM backfills WHERE name = 'web'").await;
            crate::web::check(&mut db.clone(), writer.web())
                .await
                .unwrap();
        };
        let start_fill = |writer: &EventWriter| {
            let writer = writer.clone();
            tokio::spawn(async move { writer.fill_web().await })
        };
        let first_step = async |writer: &EventWriter| {
            while writer.web().rebuilding() == Some(0) {
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        forget(&writer).await;
        let fill = start_fill(&writer);
        first_step(&writer).await;
        writer.store_logs(logs(10)).await.unwrap();
        writer.store_recording(recording()).await.unwrap();
        writer
            .delete_recordings(uuid::Uuid::nil(), vec!["s".into()])
            .await
            .unwrap();
        assert!(
            writer.web().rebuilding().is_some(),
            "the jobs waited for the whole fill"
        );
        assert_eq!(fill.await.unwrap(), Ok(10_000));
        assert_eq!(writer.web().rebuilding(), None);
        assert_eq!(count(&db, "web_views").await, 10_000);

        // Shutting down ends the step in progress and runs no other.
        forget(&writer).await;
        let fill = start_fill(&writer);
        first_step(&writer).await;
        fill.abort();
        let _ = fill.await;
        drop(writer);
        let views = count(&db, "web_views").await;
        tokio::time::timeout(Duration::from_secs(120), task)
            .await
            .expect("the writer hung")
            .unwrap();
        let after = count(&db, "web_views").await;
        assert!(
            after <= views + 2_000 && after < 10_000,
            "{views} views at shutdown, {after} once the writer ended: it went on with the fill"
        );
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn failed_web_rows_close_web_analytics_until_a_fill_adds_them() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let (writer, _task) = EventWriter::spawn(
            db.clone(),
            100,
            MAX_QUEUED_BYTES,
            None,
            Duration::from_millis(20),
        );
        writer.try_send_all(vec![view(1, 1)]).unwrap();
        rows(&db, "web_views", 1).await;
        assert_eq!(writer.web().rebuilding(), None);

        sql(
            &db,
            "CREATE TRIGGER no_views BEFORE INSERT ON web_views BEGIN SELECT RAISE(ABORT, 'no views'); END",
        )
        .await;
        writer.try_send_all(vec![view(1, 2), view(1, 3)]).unwrap();
        rows(&db, "events", 3).await;
        assert!(
            writer.web().rebuilding().is_some(),
            "web analytics answered"
        );
        // The fill fails while the trigger stands, and is tried again.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(writer.web().rebuilding().is_some());
        assert_eq!(count(&db, "web_views").await, 1);

        sql(&db, "DROP TRIGGER no_views").await;
        tokio::time::timeout(Duration::from_secs(30), async {
            while writer.web().rebuilding().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the fill never ended");
        assert_eq!(count(&db, "web_views").await, 3);
        assert_eq!(
            count(&db, "web_sessions WHERE pageviews = 3 AND exit_path = '/3'").await,
            1
        );
    }

    /// The transaction that stores events without their web rows marks the fill behind before it commits, so a
    /// query that sees those events never reads the web tables without them.
    #[tokio::test]
    async fn a_failed_web_savepoint_says_behind_before_its_events_commit() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        sql(
            &db,
            "CREATE TRIGGER no_views BEFORE INSERT ON web_views BEGIN SELECT RAISE(ABORT, 'no views'); END",
        )
        .await;
        let fill = crate::web::Fill::default();
        let batch: Vec<Queued> = [view(1, 1), view(1, 2)]
            .into_iter()
            .map(|event| Queued {
                event,
                segment: None,
                _budget: None,
            })
            .collect();
        let surveys = crate::surveys::Cache::default();
        let written = write(
            &mut db.clone(),
            &batch,
            &mut Known::default(),
            (&fill, &surveys),
        )
        .await
        .unwrap();
        // The writer's own `web_failed` has not run: the events are visible, and the fill already says so.
        assert!(written.web_failed);
        assert_eq!(count(&db, "events").await, 2);
        assert_eq!(count(&db, "web_views").await, 0);
        assert!(fill.rebuilding().is_some());
    }

    /// A batch of two transactions: the first commits its events without web rows while the second keeps failing
    /// and retrying, and the fill says behind from that first commit on.
    #[tokio::test]
    async fn a_batch_says_behind_from_the_commit_of_its_first_transaction() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        sql(
            &db,
            "CREATE TRIGGER no_views BEFORE INSERT ON web_views BEGIN SELECT RAISE(ABORT, 'no views'); END",
        )
        .await;
        sql(
            &db,
            "CREATE TRIGGER slow BEFORE INSERT ON events BEGIN SELECT RAISE(ABORT, 'slow') \
             WHERE NEW.distinct_id = 'slow'; END",
        )
        .await;
        let pad = "x".repeat(MAX_BATCH_BYTES / 3);
        let batch: Vec<Queued> = ["first", "slow"]
            .into_iter()
            .map(|id| {
                let mut event = view(1, 1);
                event.distinct_id = id.to_owned();
                event.properties =
                    serde_json::json!({ "$session_id": "s1", "pad": pad }).to_string();
                Queued {
                    event,
                    segment: None,
                    _budget: None,
                }
            })
            .collect();
        let fill = Arc::new(crate::web::Fill::default());
        let (mut writing, filling) = (db.clone(), fill.clone());
        let task = tokio::spawn(async move {
            let surveys = crate::surveys::Cache::default();
            write_events(
                &mut writing,
                &batch,
                None,
                &mut Known::default(),
                (&filling, &surveys),
            )
            .await
        });
        rows(&db, "events", 1).await;
        assert!(fill.rebuilding().is_some());
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            !task.is_finished(),
            "the second transaction is still retrying"
        );
        sql(&db, "DROP TRIGGER slow").await;
        assert!(task.await.unwrap());
        assert_eq!(count(&db, "events").await, 2);
        assert!(fill.rebuilding().is_some());
    }

    /// The batch spans a segment closed after the last sync and the one after it. While its store waits for the
    /// write turn, a sync already covers it and nothing is deleted; once stored, only the closed segment goes.
    #[tokio::test]
    async fn a_batch_is_stored_after_its_segments_sync_and_before_any_is_deleted() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let dir = std::env::temp_dir().join(format!("oxtrail-writer-{}", uuid::Uuid::now_v7()));
        let spool = Mutex::new(Spool::open(&dir).unwrap());
        let append = |event: NewEvent| {
            let segment = lock(&spool).append(&Lines::new(std::slice::from_ref(&event)).unwrap());
            Queued {
                event,
                segment: Some(segment.unwrap()),
                _budget: None,
            }
        };
        let mut batch = vec![append(pageview("{}".into()))];
        sync_spool(&spool).await;
        batch.push(append(pageview("{}".into())));
        lock(&spool).close_current();
        batch.push(append(pageview("{}".into())));
        let [old, new] = [batch[0].segment, batch[2].segment].map(Option::unwrap);
        let all = HashMap::from([(old, 2), (new, 1)]);
        assert!(!lock(&spool).covers(&all));
        let files = || {
            let mut files: Vec<_> = std::fs::read_dir(&dir)
                .unwrap()
                .map(|entry| entry.unwrap().file_name())
                .collect();
            files.sort();
            files
        };
        let both = files();
        assert_eq!(both.len(), 2);

        let mut held = db.clone();
        let turn = held.transaction().await.unwrap();
        let (mut writing, mut known, fill) =
            (db.clone(), Known::default(), crate::web::Fill::default());
        let surveys = crate::surveys::Cache::default();
        let write = write_events(
            &mut writing,
            &batch,
            Some(&spool),
            &mut known,
            (&fill, &surveys),
        );
        let check = async {
            tokio::time::timeout(Duration::from_secs(120), async {
                while !lock(&spool).covers(&all) {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
            })
            .await
            .expect("the batch is synced before its store, which waits for the turn");
            tokio::time::sleep(Duration::from_millis(100)).await;
            assert_eq!(count(&db, "events").await, 0);
            assert_eq!(files(), both, "nothing is deleted before the store");
            turn.rollback().await.unwrap();
        };
        tokio::join!(write, check);
        assert_eq!(count(&db, "events").await, 3);
        assert_eq!(
            files(),
            [std::ffi::OsString::from(format!("{new:020}.jsonl"))],
            "the closed segment is deleted, the open one stays"
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    /// A commit that errs may still have stored the events, as after an I/O error once the write is durable: the
    /// fill stays behind. Here a deferred foreign key fails the commit after the web rows failed.
    #[tokio::test]
    async fn a_failed_commit_keeps_the_fill_behind() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        for statement in [
            "CREATE TRIGGER no_views BEFORE INSERT ON web_views BEGIN SELECT RAISE(ABORT, 'no views'); END",
            "PRAGMA foreign_keys = ON",
            "CREATE TABLE late_parent (id INTEGER PRIMARY KEY)",
            "CREATE TABLE late_child (parent INTEGER REFERENCES late_parent(id) DEFERRABLE INITIALLY DEFERRED)",
            "CREATE TRIGGER late AFTER INSERT ON events BEGIN INSERT INTO late_child VALUES (7); END",
        ] {
            sql(&db, statement).await;
        }
        let fill = crate::web::Fill::default();
        let batch = vec![Queued {
            event: view(1, 1),
            segment: None,
            _budget: None,
        }];
        let surveys = crate::surveys::Cache::default();
        let error = write(
            &mut db.clone(),
            &batch,
            &mut Known::default(),
            (&fill, &surveys),
        )
        .await
        .err()
        .expect("the commit fails");
        assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
        assert!(fill.rebuilding().is_some());
    }

    /// Behind with no fill queued, as after a failed commit whose retry stored nothing: the next batch queues a fill,
    /// and it ends the state.
    #[tokio::test(flavor = "multi_thread")]
    async fn a_batch_queues_a_fill_while_behind_without_one() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let (writer, _task) = EventWriter::spawn(
            db.clone(),
            100,
            MAX_QUEUED_BYTES,
            None,
            Duration::from_millis(20),
        );
        writer.web().fall_behind();
        writer.try_send_all(vec![view(1, 1)]).unwrap();
        rows(&db, "events", 1).await;
        tokio::time::timeout(Duration::from_secs(60), async {
            while writer.web().rebuilding().is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("no fill ended the state");
        assert_eq!(count(&db, "web_views").await, 1);
    }
}
