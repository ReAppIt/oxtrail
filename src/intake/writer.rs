use std::collections::{HashMap, HashSet};
use std::path::Path;
use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use super::spool::{self, Spool};

use crate::errors::ExceptionStep;
use crate::errors::store::Linked;
use crate::models::Event;
use crate::persons::PersonStep;
use crate::persons::store::{self, EventRef};

/// Most events written in one transaction.
const MAX_BATCH: usize = 1_000;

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

/// Intake can't take the events now (queue full, or the spool unwritable): answer 503 so the SDK retries.
#[derive(Debug, PartialEq, Eq)]
pub struct QueueFull;

/// Hands events to the one task that writes them, in batches.
#[derive(Clone)]
pub struct EventWriter {
    sender: mpsc::Sender<Queued>,
    spool: Option<Arc<Mutex<Spool>>>,
}

/// An event and the spool segment holding it.
struct Queued {
    event: NewEvent,
    segment: Option<u64>,
}

impl EventWriter {
    /// Starts the writer task with the queue in memory only. It ends once every `EventWriter`
    /// clone is dropped and the queue is empty.
    pub fn start(db: toasty::Db, capacity: usize) -> (Self, JoinHandle<()>) {
        Self::spawn(db, capacity, None)
    }

    /// Starts the writer task with every accepted event spooled in `dir` until stored.
    /// Store what a previous run left there with [`recover`] first.
    pub fn start_spooled(
        db: toasty::Db,
        capacity: usize,
        dir: &Path,
    ) -> std::io::Result<(Self, JoinHandle<()>)> {
        let spool = Arc::new(Mutex::new(Spool::open(dir)?));
        Ok(Self::spawn(db, capacity, Some(spool)))
    }

    fn spawn(
        db: toasty::Db,
        capacity: usize,
        spool: Option<Arc<Mutex<Spool>>>,
    ) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(capacity);
        let task = tokio::spawn(run(db, receiver, spool.clone()));
        (Self { sender, spool }, task)
    }

    /// Queues all of `events` or none of them.
    pub fn try_send_all(&self, events: Vec<NewEvent>) -> Result<(), QueueFull> {
        if events.is_empty() {
            return Ok(());
        }
        // One lock over spooling and queueing, so the queue keeps the spool's order.
        let mut spool = self.spool.as_ref().map(|spool| lock(spool));
        let permits = self
            .sender
            .try_reserve_many(events.len())
            .map_err(|_| QueueFull)?;
        let segment = match spool.as_deref_mut().map(|spool| spool.append(&events)) {
            Some(Ok(id)) => Some(id),
            Some(Err(error)) => {
                tracing::error!(%error, "cannot write the spool; refusing events");
                return Err(QueueFull);
            }
            None => None,
        };
        for (permit, event) in permits.zip(events) {
            permit.send(Queued { event, segment });
        }
        Ok(())
    }
}

fn lock(spool: &Mutex<Spool>) -> std::sync::MutexGuard<'_, Spool> {
    spool.lock().unwrap_or_else(PoisonError::into_inner)
}

/// Stores the events a previous run spooled but may not have written, then deletes its segments.
/// Events already stored are skipped, so their person changes don't apply twice.
pub async fn recover(db: &mut toasty::Db, dir: &Path) -> anyhow::Result<usize> {
    let (events, files) = spool::leftovers(dir)?;
    let mut seen = HashSet::new();
    let mut fresh = Vec::new();
    for event in events {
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
            });
        }
    }
    for chunk in fresh.chunks(MAX_BATCH) {
        write(db, chunk).await?;
    }
    for file in files {
        std::fs::remove_file(file)?;
    }
    Ok(fresh.len())
}

/// Writes batches in order. A failed batch is retried with backoff, never dropped, so a full
/// queue makes intake answer 503 meanwhile; after [`ATTEMPTS`] it's written one event at a time.
async fn run(
    mut db: toasty::Db,
    mut receiver: mpsc::Receiver<Queued>,
    spool: Option<Arc<Mutex<Spool>>>,
) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    while receiver.recv_many(&mut batch, MAX_BATCH).await > 0 {
        if let Some(spool) = &spool
            && let Err(error) = lock(spool).sync()
        {
            tracing::warn!(%error, "could not flush the spool");
        }
        write_with_retries(&mut db, &batch).await;
        if let Some(spool) = &spool {
            let mut stored: HashMap<u64, u64> = HashMap::new();
            for queued in &batch {
                if let Some(segment) = queued.segment {
                    *stored.entry(segment).or_default() += 1;
                }
            }
            let mut spool = lock(spool);
            for (segment, count) in stored {
                spool.stored(segment, count);
            }
        }
        batch.clear();
    }
    if let Some(spool) = &spool
        && let Err(error) = lock(spool).close_current()
    {
        tracing::warn!(%error, "could not close the spool");
    }
}

/// Tries of a whole batch before it's written event by event.
const ATTEMPTS: u32 = 10;

async fn write_with_retries(db: &mut toasty::Db, batch: &[Queued]) {
    let mut delay = Duration::from_millis(100);
    for attempt in 1..=ATTEMPTS {
        match write(db, batch).await {
            Ok(()) => return,
            Err(error) => {
                tracing::error!(%error, attempt, count = batch.len(), "batch write failed; retrying");
                tokio::time::sleep(delay).await;
                delay = (delay * 2).min(Duration::from_secs(30));
            }
        }
    }
    for queued in batch {
        if let Err(error) = write(db, std::slice::from_ref(queued)).await {
            tracing::error!(%error, uuid = %queued.event.uuid, "event lost: it can't be written");
        }
    }
}

async fn write(db: &mut toasty::Db, batch: &[Queued]) -> toasty::Result<()> {
    let mut tx = db.transaction().await?;
    for Queued { event, .. } in batch {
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
                    Ok(()) => savepoint.commit().await?,
                    Err(error) => {
                        tracing::error!(%error, uuid = %event.uuid, "person update failed");
                        savepoint.rollback().await?;
                    }
                }
            }
        }
        let mut properties = std::borrow::Cow::Borrowed(event.properties.as_str());
        if let Some(step) = &event.exception {
            let mut savepoint = tx.transaction().await?;
            let now = crate::clock::now_ms();
            match crate::errors::store::link(
                &mut savepoint,
                event.project_id,
                step,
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
                    properties = std::borrow::Cow::Owned(with_issue(&event.properties, issue));
                }
                Err(error) => {
                    tracing::error!(%error, uuid = %event.uuid, "linking an exception to its issue failed");
                    savepoint.rollback().await?;
                }
            }
        }
        Event::upsert_by_uuid(event.uuid)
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
    }
    tx.commit().await
}

/// The event's properties with `$exception_issue_id` set, as cymbal writes it back.
fn with_issue(properties: &str, issue: uuid::Uuid) -> String {
    let mut object: serde_json::Map<String, serde_json::Value> =
        serde_json::from_str(properties).unwrap_or_default();
    object.insert(
        "$exception_issue_id".into(),
        serde_json::Value::String(issue.to_string()),
    );
    serde_json::Value::Object(object).to_string()
}
