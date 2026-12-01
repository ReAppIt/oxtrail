use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use toasty::db::{Capability, ConnectContext, Driver};
use toasty::migration::MigrationSet;
use toasty_core::driver::operation::Transaction;
use toasty_core::driver::{Connection, ExecResponse, Operation};
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::stmt::Statement;
use toasty_core::{Result, Schema};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

static MIGRATIONS: MigrationSet = toasty::embed_migrations!();

/// Connects to `url` (a Toasty URL such as `turso:data/oxtrail.db`) and applies pending migrations.
pub async fn open(url: &str) -> anyhow::Result<toasty::Db> {
    let driver = OneWriter {
        inner: toasty_driver_turso::Turso::new(url)?,
        turn: Arc::new(Semaphore::new(1)),
    };
    let db = toasty::Db::builder()
        .models(toasty::models!(crate::*))
        .build(driver)
        .await?;
    let report = MIGRATIONS.apply(&db).await?;
    tracing::info!(
        applied = report.applied(),
        skipped = report.skipped(),
        "migrations"
    );
    Ok(db)
}

/// Turso fails a second writer at once with "database is locked", and its busy timeout spins a
/// core while it waits; so this process's writes take turns here, each waiting asynchronously.
#[derive(Debug)]
struct OneWriter<D> {
    inner: D,
    turn: Arc<Semaphore>,
}

#[async_trait]
impl<D: Driver> Driver for OneWriter<D> {
    fn url(&self) -> Cow<'_, str> {
        self.inner.url()
    }

    fn capability(&self) -> &'static Capability {
        self.inner.capability()
    }

    async fn connect(&self, cx: &ConnectContext) -> Result<Box<dyn Connection>> {
        Ok(Box::new(Gated {
            inner: self.inner.connect(cx).await?,
            turn: self.turn.clone(),
            held: None,
        }))
    }

    fn max_connections(&self) -> Option<usize> {
        self.inner.max_connections()
    }

    async fn reset_db(&self) -> Result<()> {
        self.inner.reset_db().await
    }
}

/// A connection that holds the write turn from `BEGIN` to `COMMIT` or `ROLLBACK`, and for each
/// write outside a transaction.
#[derive(Debug)]
struct Gated {
    inner: Box<dyn Connection>,
    turn: Arc<Semaphore>,
    held: Option<OwnedSemaphorePermit>,
}

/// The turn, unless the connection's open transaction (`held`) already has it.
async fn ensure_turn(turn: &Arc<Semaphore>, held: bool) -> Option<OwnedSemaphorePermit> {
    match held {
        true => None,
        false => Some(wait(turn).await),
    }
}

async fn wait(turn: &Arc<Semaphore>) -> OwnedSemaphorePermit {
    turn.clone()
        .acquire_owned()
        .await
        .expect("the semaphore is never closed")
}

/// Whether `op`, run outside a transaction, writes.
fn writes(op: &Operation) -> bool {
    match op {
        Operation::QuerySql(query) => !matches!(query.stmt, Statement::Query(_)),
        Operation::RawSql(raw) => {
            let sql = raw.sql.trim_start().to_ascii_uppercase();
            !(sql.starts_with("SELECT") || sql.starts_with("WITH"))
        }
        Operation::GetByKey(_)
        | Operation::FindPkByIndex(_)
        | Operation::QueryPk(_)
        | Operation::Scan(_)
        | Operation::Transaction(_) => false,
        _ => true,
    }
}

#[async_trait]
impl Connection for Gated {
    async fn exec(&mut self, schema: &Arc<Schema>, op: Operation) -> Result<ExecResponse> {
        match &op {
            Operation::Transaction(Transaction::Start { read_only, .. })
                if !read_only && self.held.is_none() =>
            {
                let turn = wait(&self.turn).await;
                let result = self.inner.exec(schema, op).await;
                if result.is_ok() {
                    self.held = Some(turn);
                }
                result
            }
            Operation::Transaction(Transaction::Commit | Transaction::Rollback) => {
                let result = self.inner.exec(schema, op).await;
                self.held = None;
                result
            }
            _ if self.held.is_none() && writes(&op) => {
                let _turn = wait(&self.turn).await;
                self.inner.exec(schema, op).await
            }
            _ => self.inner.exec(schema, op).await,
        }
    }

    fn is_valid(&self) -> bool {
        self.inner.is_valid()
    }

    async fn ping(&mut self) -> Result<()> {
        self.inner.ping().await
    }

    async fn push_schema(&mut self, schema: &Schema) -> Result<()> {
        let _turn = ensure_turn(&self.turn, self.held.is_some()).await;
        self.inner.push_schema(schema).await
    }

    async fn applied_migrations(&mut self) -> Result<Vec<AppliedMigration>> {
        self.inner.applied_migrations().await
    }

    async fn apply_migration(&mut self, id: u64, name: &str, migration: &Migration) -> Result<()> {
        let _turn = ensure_turn(&self.turn, self.held.is_some()).await;
        self.inner.apply_migration(id, name, migration).await
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::models::Project;

    /// Without the turn, the second write failed at once with "database is locked".
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_waits_for_an_open_transaction() {
        let dir = std::env::temp_dir().join(format!("oxtrail-gate-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("turso:{}", dir.join("oxtrail.db").display());
        let mut db = open(&url).await.unwrap();
        let project = |name: &str| {
            toasty::create!(Project {
                name: name.to_owned(),
                api_token: format!("phc_{name}"),
                created_at_ms: 0,
            })
        };
        let mut other = db.clone();
        let mut tx = db.transaction().await.unwrap();
        project("first").exec(&mut tx).await.unwrap();
        let second = tokio::spawn(async move { project("second").exec(&mut other).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "the second write didn't wait");
        tx.commit().await.unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(Project::all().exec(&mut db).await.unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}
