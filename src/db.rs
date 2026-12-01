use std::borrow::Cow;
use std::sync::Arc;

use async_trait::async_trait;
use toasty::db::{Capability, ConnectContext, Driver};
use toasty::migration::{MigrationFile, MigrationSet};
use toasty_core::driver::operation::Transaction;
use toasty_core::driver::{Connection, ExecResponse, Operation};
use toasty_core::schema::db::{AppliedMigration, Migration};
use toasty_core::stmt::{Statement, Type, Value};
use toasty_core::{Result, Schema};
use tokio::sync::{OwnedSemaphorePermit, Semaphore};

static MIGRATIONS: MigrationSet = toasty::embed_migrations!();

/// Connects to `url` (a Toasty URL such as `turso:data/oxtrail.db`) and applies pending migrations.
pub async fn open(url: &str) -> anyhow::Result<toasty::Db> {
    let db = connect(url).await?;
    migrate(&db, MIGRATIONS.migrations()).await?;
    Ok(db)
}

async fn connect(url: &str) -> anyhow::Result<toasty::Db> {
    let driver = OneWriter {
        inner: toasty_driver_turso::Turso::new(url)?,
        turn: Arc::new(Semaphore::new(1)),
    };
    Ok(toasty::Db::builder()
        .models(toasty::models!(crate::*))
        .build(driver)
        .await?)
}

/// Applies the pending of `migrations`, numbering projects before [`UNIQUE_NUMBERS`] needs it.
async fn migrate(db: &toasty::Db, migrations: &'static [MigrationFile]) -> anyhow::Result<()> {
    let numbered = migrations
        .iter()
        .position(|migration| migration.name().starts_with(UNIQUE_NUMBERS))
        .unwrap_or(migrations.len());
    let before = MigrationSet::new(&migrations[..numbered]).apply(db).await?;
    if numbered < migrations.len() {
        number_projects(db).await?;
    }
    let after = MigrationSet::new(&migrations[numbered..]).apply(db).await?;
    tracing::info!(
        applied = before.applied() + after.applied(),
        skipped = before.skipped() + after.skipped(),
        "migrations"
    );
    Ok(())
}

/// The migration that makes project numbers non-null and unique.
const UNIQUE_NUMBERS: &str = "0010_";

/// Gives each project without a number, or with one an older project has, the next free one,
/// oldest first, so [`UNIQUE_NUMBERS`] can apply; a no-op after it has.
async fn number_projects(db: &toasty::Db) -> anyhow::Result<()> {
    let mut db = db.clone();
    let rows = toasty::sql::query(
        "SELECT id, CAST(coalesce(sentry_number, 0) AS INTEGER) FROM projects \
         ORDER BY created_at_ms, id",
    )
    .column_types([Type::Bytes, Type::I64])
    .exec(&mut db)
    .await?;
    let projects: Vec<(Vec<u8>, i64)> = rows
        .into_iter()
        .filter_map(|row| match row {
            Value::Record(record) => match record.fields.as_slice() {
                [Value::Bytes(id), Value::I64(number)] => Some((id.clone(), *number)),
                _ => None,
            },
            _ => None,
        })
        .collect();
    let mut next = projects
        .iter()
        .map(|(_, number)| *number)
        .max()
        .unwrap_or(0);
    let mut taken = std::collections::HashSet::new();
    for (id, number) in projects {
        if number > 0 && taken.insert(number) {
            continue;
        }
        next += 1;
        taken.insert(next);
        toasty::sql::statement("UPDATE projects SET sentry_number = ?1 WHERE id = ?2")
            .bind(next)
            .bind(id)
            .exec(&mut db)
            .await?;
    }
    Ok(())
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

    fn temporary_url(name: &str) -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("oxtrail-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("turso:{}", dir.join("oxtrail.db").display());
        (dir, url)
    }

    async fn insert(db: &toasty::Db, sql: &str, id: uuid::Uuid, created_at_ms: i64) {
        toasty::sql::statement(sql)
            .bind(id.as_bytes().to_vec())
            .bind(format!("phc_{id}"))
            .bind(created_at_ms)
            .exec(&mut db.clone())
            .await
            .unwrap();
    }

    /// Projects made before numbers (0005), or that took the same one, get their own.
    #[tokio::test(flavor = "multi_thread")]
    async fn old_databases_open_with_a_unique_number_for_every_project() {
        let (dir, url) = temporary_url("numbers");
        let all = MIGRATIONS.migrations();
        let at = |prefix: &str| {
            all.iter()
                .position(|m| m.name().starts_with(prefix))
                .unwrap()
        };
        let [first, second, third, fourth] = [(); 4].map(|()| uuid::Uuid::now_v7());
        {
            let db = connect(&url).await.unwrap();
            migrate(&db, &all[..at("0005_")]).await.unwrap();
            let before_numbers = "INSERT INTO projects (id, name, api_token, created_at_ms) \
                VALUES (?1, 'Old', ?2, ?3)";
            insert(&db, before_numbers, first, 1).await;
            migrate(&db, &all[..at("0010_")]).await.unwrap();
            let numbered = "INSERT INTO projects (id, name, api_token, created_at_ms, sentry_number) \
                VALUES (?1, 'Raced', ?2, ?3, 7)";
            insert(&db, numbered, second, 2).await;
            insert(&db, numbered, third, 3).await;
            insert(&db, before_numbers, fourth, 4).await;
        }
        let mut db = open(&url).await.unwrap();
        let mut numbers: Vec<(uuid::Uuid, i64)> = Project::all()
            .exec(&mut db)
            .await
            .unwrap()
            .into_iter()
            .map(|project| (project.id, project.number))
            .collect();
        numbers.sort();
        assert_eq!(
            numbers,
            vec![(first, 8), (second, 7), (third, 9), (fourth, 10)]
        );
        let token = format!("phc_{first}");
        let found = Project::filter_by_api_token(&token)
            .first()
            .exec(&mut db)
            .await
            .unwrap();
        assert_eq!(found.map(|project| project.id), Some(first));
        let indexes = toasty::sql::query(
            "SELECT CAST(name AS TEXT) FROM sqlite_schema WHERE type = 'index' AND tbl_name = 'projects'",
        )
        .column_types([Type::String])
        .exec(&mut db)
        .await
        .unwrap();
        assert!(
            format!("{indexes:?}").contains("index_projects_by_api_token"),
            "{indexes:?}"
        );
        let duplicate = toasty::create!(Project {
            name: "Copy".to_owned(),
            api_token: token,
            created_at_ms: 5,
            number: 11,
        })
        .exec(&mut db)
        .await;
        assert!(duplicate.is_err(), "a token is unique again");
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Without the turn, the second write failed at once with "database is locked".
    #[tokio::test(flavor = "multi_thread")]
    async fn a_write_waits_for_an_open_transaction() {
        let dir = std::env::temp_dir().join(format!("oxtrail-gate-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("turso:{}", dir.join("oxtrail.db").display());
        let mut db = open(&url).await.unwrap();
        let project = |name: &str, number: i64| {
            toasty::create!(Project {
                name: name.to_owned(),
                api_token: format!("phc_{name}"),
                created_at_ms: 0,
                number,
            })
        };
        let mut other = db.clone();
        let mut tx = db.transaction().await.unwrap();
        project("first", 1).exec(&mut tx).await.unwrap();
        let second = tokio::spawn(async move { project("second", 2).exec(&mut other).await });
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(!second.is_finished(), "the second write didn't wait");
        tx.commit().await.unwrap();
        second.await.unwrap().unwrap();
        assert_eq!(Project::all().exec(&mut db).await.unwrap().len(), 2);
        let _ = std::fs::remove_dir_all(dir);
    }
}
