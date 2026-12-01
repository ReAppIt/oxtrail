use tokio::sync::mpsc;
use tokio::task::JoinHandle;

use crate::models::Event;
use crate::persons::PersonStep;
use crate::persons::store::{self, EventRef};

/// Most events written in one transaction.
const MAX_BATCH: usize = 1_000;

/// An event accepted by intake, waiting to be written.
#[derive(Debug, Clone)]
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
}

/// The queue is full: the caller should answer 503 so the SDK retries later.
#[derive(Debug, PartialEq, Eq)]
pub struct QueueFull;

/// Hands events to the one task that writes them, in batches.
#[derive(Clone)]
pub struct EventWriter {
    sender: mpsc::Sender<NewEvent>,
}

impl EventWriter {
    /// Starts the writer task. It ends once every `EventWriter` clone is dropped and the queue is empty.
    pub fn start(db: toasty::Db, capacity: usize) -> (Self, JoinHandle<()>) {
        let (sender, receiver) = mpsc::channel(capacity);
        (Self { sender }, tokio::spawn(run(db, receiver)))
    }

    /// Queues all of `events` or none of them.
    pub fn try_send_all(&self, events: Vec<NewEvent>) -> Result<(), QueueFull> {
        if events.is_empty() {
            return Ok(());
        }
        let permits = self
            .sender
            .try_reserve_many(events.len())
            .map_err(|_| QueueFull)?;
        for (permit, event) in permits.zip(events) {
            permit.send(event);
        }
        Ok(())
    }
}

async fn run(mut db: toasty::Db, mut receiver: mpsc::Receiver<NewEvent>) {
    let mut batch = Vec::with_capacity(MAX_BATCH);
    while receiver.recv_many(&mut batch, MAX_BATCH).await > 0 {
        if let Err(error) = write(&mut db, &batch).await {
            tracing::error!(%error, count = batch.len(), "events lost: batch write failed");
        }
        batch.clear();
    }
}

async fn write(db: &mut toasty::Db, batch: &[NewEvent]) -> toasty::Result<()> {
    let mut tx = db.transaction().await?;
    for event in batch {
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
        Event::upsert_by_uuid(event.uuid)
            .project_id(event.project_id)
            .event(&event.event)
            .distinct_id(&event.distinct_id)
            .timestamp_ms(event.timestamp_ms)
            .received_at_ms(event.received_at_ms)
            .properties(&event.properties)
            .ip(event.ip.clone())
            .or_ignore()
            .exec(&mut tx)
            .await?;
    }
    tx.commit().await
}
