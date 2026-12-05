use std::borrow::Cow;
use std::future::Future;
use std::sync::Arc;
use std::time::Duration;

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

/// Runs `work` on a task of its own, so a statement keeps its pooled connection, and the caller's read turn,
/// until it ends even if the caller is dropped; a panic in it resumes in the caller.
pub async fn detached<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    let turn = TURN.try_with(ReadTurn::clone).ok();
    let task = tokio::spawn(async move {
        let _turn = turn;
        work.await
    });
    match task.await {
        Ok(value) => value,
        Err(error) => match error.try_into_panic() {
            Ok(panic) => std::panic::resume_unwind(panic),
            Err(error) => panic!("a statement's task was cancelled: {error}"),
        },
    }
}

/// Runs one statement of a request [`detached`], holding one of the request's slots ([`Reads::bound`]) when it
/// has them; it waits in order for the slot, and a caller dropped while it waits leaves the line.
pub async fn statement<T: Send + 'static>(work: impl Future<Output = T> + Send + 'static) -> T {
    let slot = match SLOTS.try_with(Arc::clone) {
        Ok(slots) => Some(
            slots
                .acquire_owned()
                .await
                .expect("the semaphore is never closed"),
        ),
        Err(_) => None,
    };
    detached(async move {
        let _slot = slot;
        work.await
    })
    .await
}

/// How long a heavy read waits in line for a turn before it is refused.
pub const READ_WAIT: Duration = Duration::from_secs(30);

/// Memory the default bound gives each heavy read.
const READ_MEMORY: u64 = 1 << 30;

/// The default of `OXTRAIL_CONCURRENT_QUERIES`: half the cores, at most one per GiB of `memory`, at least 1.
pub fn default_concurrent_queries(cores: usize, memory: Option<u64>) -> usize {
    let by_memory = memory.map_or(usize::MAX, |bytes| (bytes / READ_MEMORY) as usize);
    (cores / 2).min(by_memory).max(1)
}

/// The bytes this process may use: its cgroup's limit or the machine's memory, whichever is less.
fn memory() -> Option<u64> {
    let read = |path: &str| std::fs::read_to_string(path).ok();
    let limit = read("/sys/fs/cgroup/memory.max")
        .or_else(|| read("/sys/fs/cgroup/memory/memory.limit_in_bytes"))
        .and_then(|text| text.trim().parse::<u64>().ok());
    let total = read("/proc/meminfo").and_then(|text| {
        let line = text.lines().find(|line| line.starts_with("MemTotal:"))?;
        let kib = line.split_whitespace().nth(1)?.parse::<u64>().ok()?;
        Some(kib * 1024)
    });
    match (limit, total) {
        (Some(limit), Some(total)) => Some(limit.min(total)),
        (limit, total) => limit.or(total),
    }
}

/// The bounds on reads: `size` heavy reads in turns at once, the rest waiting in order for at most `wait`;
/// and `statements` statements of requests at once, the rest waiting in order.
#[derive(Clone, Debug)]
pub struct Reads {
    turns: Arc<Semaphore>,
    size: usize,
    wait: Duration,
    slots: Arc<Semaphore>,
    statements: usize,
}

/// No turn came free within the wait.
#[derive(Debug)]
pub struct Busy;

/// A heavy read's turn; each statement it starts holds a clone, so the turn ends with the last of them.
#[derive(Clone)]
struct ReadTurn {
    _permit: Arc<OwnedSemaphorePermit>,
}

tokio::task_local! {
    static TURN: ReadTurn;
    static SLOTS: Arc<Semaphore>;
}

impl Reads {
    pub fn new(size: usize, statements: usize, wait: Duration) -> Self {
        let (size, statements) = (size.max(1), statements.max(1));
        Self {
            turns: Arc::new(Semaphore::new(size)),
            size,
            wait,
            slots: Arc::new(Semaphore::new(statements)),
            statements,
        }
    }

    /// `size` turns, unset [`default_concurrent_queries`]; a statement slot per core, half of Toasty's pool of
    /// two connections per core, so the other half stays free for requests that are light by construction.
    pub fn for_this_machine(size: Option<usize>) -> Self {
        let cores = std::thread::available_parallelism().map_or(1, usize::from);
        let size = size.unwrap_or_else(|| default_concurrent_queries(cores, memory()));
        Self::new(size, cores, READ_WAIT)
    }

    pub fn size(&self) -> usize {
        self.size
    }

    pub fn statements(&self) -> usize {
        self.statements
    }

    /// Turns taken, by reads still running and by abandoned reads whose statement still runs.
    pub fn taken(&self) -> usize {
        self.size - self.turns.available_permits()
    }

    /// Statement slots taken, abandoned statements that still run included.
    pub fn slots_taken(&self) -> usize {
        self.statements - self.slots.available_permits()
    }

    /// Runs `read` in a turn, after the reads that came first; a read already in a turn goes on in it.
    pub async fn run<F: Future>(&self, read: F) -> Result<F::Output, Busy> {
        if TURN.try_with(|_| ()).is_ok() {
            return Ok(read.await);
        }
        let permit = tokio::time::timeout(self.wait, self.turns.clone().acquire_owned())
            .await
            .map_err(|_| Busy)?
            .expect("the semaphore is never closed");
        let turn = ReadTurn {
            _permit: Arc::new(permit),
        };
        Ok(TURN.scope(turn, read).await)
    }

    /// Runs a request's `handler` so that each [`statement`] it runs takes one of the slots.
    pub async fn bound<F: Future>(&self, handler: F) -> F::Output {
        SLOTS.scope(self.slots.clone(), handler).await
    }
}

/// Runs `statement` on this thread once the runtime worker has handed its other tasks to a new thread, so no
/// statement ever holds a worker; on a current-thread runtime it runs in place.
async fn off_worker<T>(statement: impl Future<Output = T>) -> T {
    match tokio::runtime::Handle::try_current() {
        Ok(runtime) if runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread => {
            tokio::task::block_in_place(|| runtime.block_on(statement))
        }
        _ => statement.await,
    }
}

/// Runs a statement that holds the write turn in place and every other one [`off_worker`]: one connection holds the
/// turn at a time, so statements in place hold one worker at most, and only on a runtime with another.
async fn run_statement<T>(holds_turn: bool, statement: impl Future<Output = T>) -> T {
    let spare_worker = tokio::runtime::Handle::try_current().is_ok_and(|runtime| {
        runtime.runtime_flavor() == tokio::runtime::RuntimeFlavor::MultiThread
            && runtime.metrics().num_workers() > 1
    });
    match holds_turn && spare_worker {
        true => statement.await,
        false => off_worker(statement).await,
    }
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
/// write outside a transaction; it runs its statements with [`run_statement`].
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
                let result = run_statement(true, self.inner.exec(schema, op)).await;
                if result.is_ok() {
                    self.held = Some(turn);
                }
                result
            }
            Operation::Transaction(Transaction::Commit | Transaction::Rollback) => {
                let result = run_statement(self.held.is_some(), self.inner.exec(schema, op)).await;
                self.held = None;
                result
            }
            _ if self.held.is_none() && writes(&op) => {
                let _turn = wait(&self.turn).await;
                run_statement(true, self.inner.exec(schema, op)).await
            }
            _ => run_statement(self.held.is_some(), self.inner.exec(schema, op)).await,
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
        run_statement(true, self.inner.push_schema(schema)).await
    }

    async fn applied_migrations(&mut self) -> Result<Vec<AppliedMigration>> {
        self.inner.applied_migrations().await
    }

    async fn apply_migration(&mut self, id: u64, name: &str, migration: &Migration) -> Result<()> {
        let _turn = ensure_turn(&self.turn, self.held.is_some()).await;
        run_statement(true, self.inner.apply_migration(id, name, migration)).await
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

    /// Issues made before 0020 get their fingerprints' first sighting, and every fingerprint an id of its own.
    #[tokio::test(flavor = "multi_thread")]
    async fn old_issues_get_their_first_sighting_and_fingerprint_ids() {
        use crate::models::{ErrorFingerprint, ErrorIssue};
        let (dir, url) = temporary_url("issues");
        let all = MIGRATIONS.migrations();
        let at = all
            .iter()
            .position(|m| m.name().starts_with("0020_"))
            .unwrap();
        let [project, seen, unseen] = [(); 3].map(|()| uuid::Uuid::now_v7());
        {
            let db = connect(&url).await.unwrap();
            migrate(&db, &all[..at]).await.unwrap();
            let issue = "INSERT INTO error_issues (id, project_id, status, created_at_ms) VALUES (?1, ?2, 'active', 1)";
            let fingerprint = "INSERT INTO error_fingerprints (project_id, fingerprint, issue_id, first_seen_ms) \
                VALUES (?1, ?2, ?3, ?4)";
            for id in [seen, unseen] {
                toasty::sql::statement(issue)
                    .bind(id.as_bytes().to_vec())
                    .bind(project.as_bytes().to_vec())
                    .exec(&mut db.clone())
                    .await
                    .unwrap();
            }
            for (name, first_seen) in [("a", 30_i64), ("b", 20), ("c", 40)] {
                toasty::sql::statement(fingerprint)
                    .bind(project.as_bytes().to_vec())
                    .bind(name.to_owned())
                    .bind(seen.as_bytes().to_vec())
                    .bind(first_seen)
                    .exec(&mut db.clone())
                    .await
                    .unwrap();
            }
        }
        let mut db = open(&url).await.unwrap();
        let first_seen = |id| {
            let mut db = db.clone();
            async move {
                ErrorIssue::filter_by_id(id)
                    .get(&mut db)
                    .await
                    .unwrap()
                    .first_seen_ms
            }
        };
        assert_eq!(first_seen(seen).await, Some(20));
        assert_eq!(first_seen(unseen).await, None);
        let ids: std::collections::HashSet<Option<uuid::Uuid>> = ErrorFingerprint::all()
            .exec(&mut db)
            .await
            .unwrap()
            .into_iter()
            .map(|fingerprint| fingerprint.id)
            .collect();
        assert_eq!(ids.len(), 3, "{ids:?}");
        assert!(!ids.contains(&None));
        let _ = std::fs::remove_dir_all(dir);
    }

    /// Responses stored before submissions were kept fill them on migration: each at its latest response, ties by uuid.
    #[tokio::test(flavor = "multi_thread")]
    async fn stored_survey_responses_fill_their_submissions_once_migrated() {
        use crate::api::rows::Binds;
        let (dir, url) = temporary_url("submissions");
        let all = MIGRATIONS.migrations();
        let at = all
            .iter()
            .position(|m| m.name().ends_with("_survey_responses.sql"))
            .unwrap();
        let (project, survey, quiet) = (
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
        );
        let id = |n: u8| uuid::Uuid::from_bytes([n; 16]);
        {
            let mut db = connect(&url).await.unwrap();
            migrate(&db, &all[..at]).await.unwrap();
            for survey in [survey, quiet] {
                let mut binds = Binds::new(project);
                binds.uuid(survey);
                let sql = "INSERT INTO surveys (project_id, id, name, description, type, questions, archived, \
                    created_at_ms, updated_at_ms) VALUES (?1, ?2, hex(?2), '', 'popover', '[]', 0, 0, 0)";
                binds.execute_on(&mut db, sql).await.unwrap();
            }
            let events = [
                (survey, 1, "sent", 10, "a", "NULL"),
                (survey, 2, "dismissed", 20, "a", "1"),
                (survey, 4, "sent", 30, "b", "NULL"),
                (survey, 3, "sent", 30, "b", "NULL"),
                (survey, 5, "dismissed", 40, "c", "0"),
                (survey, 7, "abandoned", -5, "d", "1"),
                (survey, 6, "abandoned", 1, "d", "1"),
                (survey, 11, "abandoned", -5, "g", "1"),
                (survey, 10, "abandoned", -1, "g", "1"),
                (survey, 8, "shown", 50, "e", "NULL"),
                (quiet, 9, "dismissed", 60, "f", "1"),
            ];
            for (survey, n, kind, ms, submission, partial) in events {
                let mut binds = Binds::new(project);
                let (uuid, survey) = (binds.uuid(id(n)), binds.uuid(survey));
                let (kind, ms, submission) =
                    (binds.text(kind), binds.int(ms), binds.text(submission));
                let sql = format!(
                    "INSERT INTO survey_events (project_id, uuid, survey_id, kind, timestamp_ms, distinct_id, \
                     submission, partially_completed) VALUES (?1, {uuid}, {survey}, {kind}, {ms}, 'v', {submission}, {partial})"
                );
                binds.execute_on(&mut db, &sql).await.unwrap();
            }
        }
        let db = open(&url).await.unwrap();
        let types = [
            Type::Bytes,
            Type::String,
            Type::I64,
            Type::Bytes,
            Type::Bool,
        ];
        let sql = "SELECT survey_id, submission, latest_ms, latest_uuid, sent FROM survey_submissions \
            WHERE project_id = ?1 ORDER BY survey_id, submission";
        let rows = Binds::new(project).query(&db, sql, &types).await.unwrap();
        let rows: Vec<_> = rows
            .iter()
            .map(|row| {
                (
                    row.uuid(0),
                    row.text(1),
                    row.int(2),
                    row.uuid(3),
                    row.flag(4),
                )
            })
            .collect();
        assert_eq!(
            rows,
            [
                (survey, "a".to_owned(), 20, id(2), true),
                (survey, "b".to_owned(), 30, id(4), true),
                (survey, "d".to_owned(), 1, id(6), false),
                (survey, "g".to_owned(), -1, id(10), false),
                (quiet, "f".to_owned(), 60, id(9), false),
            ]
        );
        let sql = "SELECT id, submissions FROM surveys WHERE project_id = ?1 ORDER BY id";
        let counts = Binds::new(project)
            .query(&db, sql, &[Type::Bytes, Type::I64])
            .await
            .unwrap();
        let counts: Vec<_> = counts
            .iter()
            .map(|row| (row.uuid(0), row.optional_int(1)))
            .collect();
        assert_eq!(counts, [(survey, Some(2)), (quiet, None)]);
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

    /// Only guards against a hang; no outcome depends on it.
    const HANG: Duration = Duration::from_secs(60);

    /// A migrated database with one project, a pool of `size` connections, and its write turn.
    struct Pinned {
        dir: std::path::PathBuf,
        db: toasty::Db,
        turn: Arc<Semaphore>,
        project: uuid::Uuid,
    }

    impl Pinned {
        async fn new(name: &str, size: usize) -> Self {
            let (dir, url) = temporary_url(name);
            let mut db = open(&url).await.unwrap();
            let project = toasty::create!(Project {
                name: "Shop".to_owned(),
                api_token: "phc_shop".to_owned(),
                created_at_ms: 0,
                number: 1,
            })
            .exec(&mut db)
            .await
            .unwrap()
            .id;
            let turn = Arc::new(Semaphore::new(1));
            let driver = OneWriter {
                inner: toasty_driver_turso::Turso::new(&url).unwrap(),
                turn: turn.clone(),
            };
            let db = toasty::Db::builder()
                .models(toasty::models!(crate::*))
                .max_pool_size(size)
                .build(driver)
                .await
                .unwrap();
            Self {
                dir,
                db,
                turn,
                project,
            }
        }

        /// A statement that runs until the write turn the caller holds is given back.
        fn slow(&self) -> impl Future<Output = toasty::Result<Vec<crate::api::rows::Row>>> {
            crate::api::rows::Binds::new(self.project).query(
                &self.db,
                "UPDATE projects SET name = 'Renamed' WHERE id = ?1",
                &[],
            )
        }

        fn light(&self) -> impl Future<Output = toasty::Result<Vec<crate::api::rows::Row>>> {
            crate::api::rows::Binds::new(self.project).query(
                &self.db,
                "SELECT CAST(name AS TEXT) FROM projects WHERE id = ?1",
                &[Type::String],
            )
        }

        fn in_use(&self) -> usize {
            let status = self.db.pool().status();
            status.size - status.available
        }

        /// Polls `request` until its statement holds a connection, then drops it as hyper drops an abandoned handler.
        async fn abandon(&self, request: impl Future) {
            let mut request = std::pin::pin!(request);
            let started = tokio::time::Instant::now();
            while self.in_use() == 0 {
                assert!(
                    started.elapsed() < HANG,
                    "the statement never took a connection"
                );
                let polled = tokio::time::timeout(Duration::from_millis(10), &mut request).await;
                assert!(
                    polled.is_err(),
                    "the statement ended while the write turn was held"
                );
            }
        }

        async fn name(&self) -> String {
            self.light().await.unwrap()[0].text(0)
        }

        /// Waits until every connection is back in the pool.
        async fn settled(&self) {
            let started = tokio::time::Instant::now();
            while self.in_use() > 0 {
                assert!(started.elapsed() < HANG, "a connection never came back");
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        }
    }

    impl Drop for Pinned {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.dir);
        }
    }

    /// A light read is never handed the connection of a statement whose caller was dropped.
    #[tokio::test(flavor = "multi_thread")]
    async fn light_reads_never_wait_for_a_dropped_statement() {
        let pinned = Pinned::new("dropped", 2).await;
        let held = pinned.turn.clone().acquire_owned().await.unwrap();
        pinned.abandon(pinned.slow()).await;
        let light = async { tokio::join!(pinned.light(), pinned.light()) };
        let (first, second) = tokio::time::timeout(HANG, light)
            .await
            .expect("a light read waited for the dropped statement");
        assert_eq!(first.unwrap()[0].text(0), "Shop");
        assert_eq!(second.unwrap()[0].text(0), "Shop");
        assert_eq!(
            pinned.in_use(),
            1,
            "the dropped statement holds its connection"
        );
        drop(held);
        pinned.settled().await;
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_dropped_statement_still_ends_and_its_connection_is_used_again() {
        let pinned = Pinned::new("ends", 2).await;
        let held = pinned.turn.clone().acquire_owned().await.unwrap();
        pinned.abandon(pinned.slow()).await;
        drop(held);
        pinned.settled().await;
        assert_eq!(
            pinned.name().await,
            "Renamed",
            "the dropped statement ran to its end"
        );
        let first = pinned.db.connection().await.unwrap();
        let second = pinned.db.connection().await.unwrap();
        for mut connection in [first, second] {
            let rows = toasty::sql::query("SELECT CAST(1 AS INTEGER)")
                .column_types([Type::I64])
                .exec(&mut connection)
                .await
                .unwrap();
            assert!(
                matches!(rows.as_slice(), [Value::Record(row)] if row.fields == [Value::I64(1)]),
                "{rows:?}"
            );
        }
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn a_panic_in_a_detached_statement_reaches_its_caller() {
        let caller = tokio::spawn(detached(async { panic!("the statement panicked") }));
        let panic = caller.await.unwrap_err().into_panic();
        assert_eq!(
            panic.downcast_ref::<&str>(),
            Some(&"the statement panicked")
        );
    }

    /// The turn is the statement's, so a read whose client left keeps it until its statement ends.
    #[tokio::test(flavor = "multi_thread")]
    async fn an_abandoned_read_keeps_its_turn_until_its_statement_ends() {
        let pinned = Pinned::new("turn", 3).await;
        let reads = Reads::new(1, 4, Duration::from_secs(2));
        let held = pinned.turn.clone().acquire_owned().await.unwrap();
        pinned.abandon(reads.run(pinned.slow())).await;
        assert_eq!(reads.taken(), 1, "the abandoned read gave its turn back");
        assert!(reads.run(async {}).await.is_err(), "a second read ran");
        assert_eq!(pinned.name().await, "Shop", "a light read waited");
        drop(held);
        pinned.settled().await;
        let started = tokio::time::Instant::now();
        while reads.taken() > 0 {
            assert!(started.elapsed() < HANG, "the turn never came back");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        assert_eq!(reads.run(pinned.light()).await.unwrap().unwrap().len(), 1);
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn reads_take_their_turns_in_order() {
        let reads = Reads::new(1, 1, HANG);
        let (release, released) = tokio::sync::oneshot::channel::<()>();
        let holder = tokio::spawn({
            let reads = reads.clone();
            async move { reads.run(released).await }
        });
        while reads.taken() == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let order = std::sync::Mutex::new(Vec::new());
        let read = |n: u8| {
            let order = &order;
            reads.run(async move { order.lock().unwrap().push(n) })
        };
        let (mut first, mut second) = (std::pin::pin!(read(1)), std::pin::pin!(read(2)));
        for waiting in [&mut first, &mut second] {
            assert!(tokio::time::timeout(Duration::ZERO, waiting).await.is_err());
        }
        drop(release);
        let (first, second) = tokio::join!(first, second);
        assert!(first.is_ok() && second.is_ok() && holder.await.unwrap().is_ok());
        assert_eq!(*order.lock().unwrap(), [1, 2]);
    }

    /// A request's statements past its slots wait in order without a connection, so the rest of the pool
    /// stays free for statements outside the bound.
    #[tokio::test(flavor = "multi_thread")]
    async fn statements_past_the_slots_wait_without_a_connection() {
        let pinned = Pinned::new("slots", 4).await;
        let reads = Reads::new(1, 2, HANG);
        let held = pinned.turn.clone().acquire_owned().await.unwrap();
        let mut first = std::pin::pin!(reads.bound(pinned.slow()));
        let mut second = std::pin::pin!(reads.bound(pinned.slow()));
        let mut third = std::pin::pin!(reads.bound(pinned.light()));
        let started = tokio::time::Instant::now();
        while pinned.in_use() < 2 {
            assert!(
                started.elapsed() < HANG,
                "the statements never took connections"
            );
            let wait = Duration::from_millis(10);
            let _ = tokio::time::timeout(wait, &mut first).await;
            let _ = tokio::time::timeout(wait, &mut second).await;
            let _ = tokio::time::timeout(wait, &mut third).await;
        }
        assert_eq!(reads.slots_taken(), 2);
        let ran = tokio::time::timeout(Duration::from_millis(50), &mut third).await;
        assert!(ran.is_err(), "a third statement ran past two slots");
        assert_eq!(
            pinned.in_use(),
            2,
            "a statement waiting for a slot took a connection"
        );
        assert_eq!(
            pinned.name().await,
            "Shop",
            "a statement outside the bound waited"
        );
        drop(held);
        first.await.unwrap();
        second.await.unwrap();
        assert_eq!(third.await.unwrap()[0].text(0), "Renamed");
        assert_eq!(reads.slots_taken(), 0);
    }

    /// Holds its thread in every statement until `open`, as a statement bound by CPU holds its own.
    #[derive(Debug)]
    struct Holding {
        started: std::sync::mpsc::Sender<()>,
        open: Arc<(std::sync::Mutex<bool>, std::sync::Condvar)>,
    }

    #[async_trait]
    impl Connection for Holding {
        async fn exec(&mut self, _: &Arc<Schema>, _: Operation) -> Result<ExecResponse> {
            self.started.send(()).unwrap();
            let (open, opened) = &*self.open;
            let mut open = open.lock().unwrap();
            while !*open {
                open = opened.wait(open).unwrap();
            }
            Ok(ExecResponse::count(0))
        }

        async fn push_schema(&mut self, _: &Schema) -> Result<()> {
            Ok(())
        }

        async fn applied_migrations(&mut self) -> Result<Vec<AppliedMigration>> {
            Ok(Vec::new())
        }

        async fn apply_migration(&mut self, _: u64, _: &str, _: &Migration) -> Result<()> {
            Ok(())
        }
    }

    /// Runs `ops` on connections that block in each statement, on a runtime of `workers`, sharing one write turn;
    /// whether another task still runs while they all block.
    fn next_task_runs(workers: usize, ops: Vec<Operation>) -> bool {
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(workers)
            .enable_all()
            .build()
            .unwrap();
        let schema =
            runtime.block_on(async { open("turso::memory:").await.unwrap().schema().clone() });
        let open = Arc::new((std::sync::Mutex::new(false), std::sync::Condvar::new()));
        let (started, starts) = std::sync::mpsc::channel();
        let (turn, count) = (Arc::new(Semaphore::new(1)), ops.len());
        for op in ops {
            let mut connection = Gated {
                inner: Box::new(Holding {
                    started: started.clone(),
                    open: open.clone(),
                }),
                turn: turn.clone(),
                held: None,
            };
            let schema = schema.clone();
            runtime.spawn(async move { connection.exec(&schema, op).await });
        }
        for _ in 0..count {
            starts
                .recv_timeout(HANG)
                .expect("a statement never started");
        }
        let (ran, runs) = std::sync::mpsc::channel();
        runtime.spawn(async move { ran.send(()) });
        let next = runs.recv_timeout(HANG);
        *open.0.lock().unwrap() = true;
        open.1.notify_all();
        next.is_ok()
    }

    fn begin(read_only: bool) -> Operation {
        Transaction::Start {
            isolation: None,
            read_only,
            mode: toasty_core::driver::operation::TransactionMode::Default,
        }
        .into()
    }

    /// Statements outside the write turn, as every request's read is, never hold a runtime worker.
    #[test]
    fn a_statement_never_holds_a_runtime_worker() {
        assert!(
            next_task_runs(2, vec![begin(true), begin(true)]),
            "the statements held both workers"
        );
    }

    /// A statement under the write turn runs in place, on one worker, and never on a runtime's only one.
    #[test]
    fn the_write_turn_holds_one_worker_at_most() {
        assert!(
            next_task_runs(2, vec![begin(false), begin(true)]),
            "a write and a read held both workers"
        );
        assert!(
            next_task_runs(1, vec![begin(false)]),
            "a write held the only worker"
        );
    }

    #[test]
    fn the_default_bound_is_half_the_cores_and_a_gib_each() {
        const GIB: u64 = 1 << 30;
        assert_eq!(default_concurrent_queries(10, Some(8 * GIB)), 5);
        assert_eq!(default_concurrent_queries(10, Some(3 * GIB + GIB / 2)), 3);
        assert_eq!(default_concurrent_queries(2, Some(4 * GIB)), 1);
        assert_eq!(default_concurrent_queries(1, Some(GIB / 2)), 1);
        assert_eq!(default_concurrent_queries(64, None), 32);
    }
}
