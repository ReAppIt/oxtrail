//! Raw SQL for the list queries: numbered parameters, and typed reads of each row.

use serde_json::{Map, Value};
use toasty::stmt::{Type, Value as Cell};

// UUID columns read as `Bytes`: the Turso driver decodes a blob only with that hint.

/// `uuid, event, distinct_id, timestamp_ms, properties, person id, person properties, is_identified`.
pub const EVENT_COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::String,
    Type::I64,
    Type::String,
    Type::Bytes,
    Type::String,
    Type::Bool,
];

/// `id, properties, is_identified, created_at_ms`.
pub const PERSON_COLUMNS: &[Type] = &[Type::Bytes, Type::String, Type::Bool, Type::I64];

#[derive(Clone)]
enum Bind {
    Text(String),
    Int(i64),
    Real(f64),
    Uuid(uuid::Uuid),
    Flag(bool),
}

/// The parameters of one statement; `?1` is always the project.
#[derive(Clone)]
pub struct Binds(Vec<Bind>);

impl Binds {
    pub fn new(project: uuid::Uuid) -> Self {
        Self(vec![Bind::Uuid(project)])
    }

    /// Adds a parameter and returns its placeholder.
    fn push(&mut self, bind: Bind) -> String {
        self.0.push(bind);
        format!("?{}", self.0.len())
    }

    pub fn text(&mut self, value: &str) -> String {
        self.push(Bind::Text(value.to_owned()))
    }

    pub fn int(&mut self, value: i64) -> String {
        self.push(Bind::Int(value))
    }

    pub fn real(&mut self, value: f64) -> String {
        self.push(Bind::Real(value))
    }

    pub fn uuid(&mut self, value: uuid::Uuid) -> String {
        self.push(Bind::Uuid(value))
    }

    pub fn flag(&mut self, value: bool) -> String {
        self.push(Bind::Flag(value))
    }

    /// How many parameters are bound, to [`Binds::rewind`] to.
    pub fn mark(&self) -> usize {
        self.0.len()
    }

    /// Unbinds the parameters bound since `mark`; the statement must not use their placeholders.
    pub fn rewind(&mut self, mark: usize) {
        self.0.truncate(mark);
    }

    /// Runs `sql` as one of the request's statements ([`crate::db::statement`]); debug builds panic unless it uses
    /// `?1` to `?n` for its n values, since Turso refuses a value beyond the statement's highest placeholder.
    pub async fn query(
        self,
        db: &toasty::Db,
        sql: &str,
        columns: &[Type],
    ) -> toasty::Result<Vec<Row>> {
        let (mut db, query) = (db.clone(), self.prepare(sql).column_types(columns.to_vec()));
        let values = crate::db::statement(async move { query.exec(&mut db).await }).await?;
        Ok(records(values))
    }

    /// Runs `sql` on `executor` in place, such as inside a transaction.
    pub async fn query_on(
        self,
        executor: &mut dyn toasty::Executor,
        sql: &str,
        columns: &[Type],
    ) -> toasty::Result<Vec<Row>> {
        let query = self.prepare(sql).column_types(columns.to_vec());
        Ok(records(query.exec(executor).await?))
    }

    /// Runs the write `sql` on `executor`; returns how many rows it changed.
    pub async fn execute_on(
        self,
        executor: &mut dyn toasty::Executor,
        sql: &str,
    ) -> toasty::Result<u64> {
        self.check(sql);
        let mut statement = toasty::sql::statement(sql);
        for bind in self.0 {
            statement = match bind {
                Bind::Text(value) => statement.bind(value),
                Bind::Int(value) => statement.bind(value),
                Bind::Real(value) => statement.bind(value),
                Bind::Uuid(value) => statement.bind(value.as_bytes().to_vec()),
                Bind::Flag(value) => statement.bind(value),
            };
        }
        statement.exec(executor).await
    }

    fn check(&self, sql: &str) {
        debug_assert_eq!(
            placeholders(sql),
            (1..=self.0.len()).collect(),
            "{} values bound, the placeholders of: {sql}",
            self.0.len()
        );
    }

    fn prepare(self, sql: &str) -> toasty::sql::Query {
        self.check(sql);
        let mut query = toasty::sql::query(sql);
        for bind in self.0 {
            query = match bind {
                Bind::Text(value) => query.bind(value),
                Bind::Int(value) => query.bind(value),
                Bind::Real(value) => query.bind(value),
                // Toasty stores UUIDs as 16-byte blobs; its Turso driver can't bind a Uuid in raw SQL yet.
                Bind::Uuid(value) => query.bind(value.as_bytes().to_vec()),
                Bind::Flag(value) => query.bind(value),
            };
        }
        query
    }
}

fn records(values: Vec<Cell>) -> Vec<Row> {
    values
        .into_iter()
        .filter_map(|value| match value {
            Cell::Record(record) => Some(Row(record.fields)),
            _ => None,
        })
        .collect()
}

/// The numbers of the `?N` placeholders in `sql`, outside quotes.
fn placeholders(sql: &str) -> std::collections::BTreeSet<usize> {
    let bytes = sql.as_bytes();
    let (mut found, mut quote, mut at) = (std::collections::BTreeSet::new(), None, 0);
    while at < bytes.len() {
        match (quote, bytes[at]) {
            (Some(open), byte) if byte == open => quote = None,
            (Some(_), _) => {}
            (None, byte @ (b'\'' | b'"' | b'`')) => quote = Some(byte),
            (None, b'?') => {
                let digits = bytes[at + 1..]
                    .iter()
                    .take_while(|byte| byte.is_ascii_digit());
                let end = at + 1 + digits.count();
                found.extend(sql[at + 1..end].parse::<usize>().ok());
                at = end - 1;
            }
            (None, _) => {}
        }
        at += 1;
    }
    found
}

#[cfg(test)]
impl Binds {
    /// The steps of Turso's `EXPLAIN QUERY PLAN` for `sql`, such as `SEARCH e USING INDEX …`.
    pub async fn plan(self, db: &toasty::Db, sql: &str) -> Vec<String> {
        let types = [Type::I64, Type::I64, Type::I64, Type::String];
        let rows = self
            .query(db, &format!("EXPLAIN QUERY PLAN {sql}"), &types)
            .await
            .unwrap();
        rows.iter().map(|row| row.text(3)).collect()
    }
}

/// One result row; the readers fall back to empty values, since the columns are typed.
pub struct Row(Vec<Cell>);

impl Row {
    fn cell(&self, index: usize) -> &Cell {
        self.0.get(index).unwrap_or(&Cell::Null)
    }

    pub fn text(&self, index: usize) -> String {
        match self.cell(index) {
            Cell::String(text) => text.clone(),
            _ => String::new(),
        }
    }

    pub fn int(&self, index: usize) -> i64 {
        match self.cell(index) {
            Cell::I64(number) => *number,
            _ => 0,
        }
    }

    /// Moves a text column out, leaving NULL; anything else reads as empty.
    pub fn take_text(&mut self, index: usize) -> String {
        self.take_optional_text(index).unwrap_or_default()
    }

    /// Moves a text column out, leaving NULL; NULL reads as `None`.
    pub fn take_optional_text(&mut self, index: usize) -> Option<String> {
        match self
            .0
            .get_mut(index)
            .map(|cell| std::mem::replace(cell, Cell::Null))
        {
            Some(Cell::String(text)) => Some(text),
            _ => None,
        }
    }

    /// A text column; NULL reads as `None`.
    pub fn optional_text(&self, index: usize) -> Option<String> {
        match self.cell(index) {
            Cell::String(text) => Some(text.clone()),
            _ => None,
        }
    }

    /// An integer column; NULL reads as `None`.
    pub fn optional_int(&self, index: usize) -> Option<i64> {
        match self.cell(index) {
            Cell::I64(number) => Some(*number),
            _ => None,
        }
    }

    /// A `REAL` column; NULL reads as `None`.
    pub fn float(&self, index: usize) -> Option<f64> {
        match self.cell(index) {
            Cell::F64(number) => Some(*number),
            Cell::I64(number) => Some(*number as f64),
            _ => None,
        }
    }

    /// A boolean column; NULL reads as `None`.
    pub fn optional_flag(&self, index: usize) -> Option<bool> {
        match self.cell(index) {
            Cell::Null => None,
            _ => Some(self.flag(index)),
        }
    }

    pub fn flag(&self, index: usize) -> bool {
        match self.cell(index) {
            Cell::Bool(flag) => *flag,
            Cell::I64(number) => *number != 0,
            _ => false,
        }
    }

    pub fn optional_uuid(&self, index: usize) -> Option<uuid::Uuid> {
        match self.cell(index) {
            Cell::Uuid(id) => Some(*id),
            Cell::Bytes(bytes) => uuid::Uuid::from_slice(bytes).ok(),
            _ => None,
        }
    }

    pub fn uuid(&self, index: usize) -> uuid::Uuid {
        self.optional_uuid(index).unwrap_or_default()
    }

    /// A `BLOB` column; anything else reads as empty.
    pub fn bytes(&self, index: usize) -> Vec<u8> {
        match self.cell(index) {
            Cell::Bytes(bytes) => bytes.clone(),
            _ => Vec::new(),
        }
    }

    /// A JSON object column; anything else reads as `{}`.
    pub fn object(&self, index: usize) -> Map<String, Value> {
        serde_json::from_str(&self.text(index)).unwrap_or_default()
    }
}

/// `<ms>_<uuid>`, the position after which the next page starts.
pub fn cursor_after(cursor: &str) -> Option<(i64, uuid::Uuid)> {
    let (ms, id) = cursor.split_once('_')?;
    Some((ms.parse().ok()?, uuid::Uuid::parse_str(id).ok()?))
}

/// RFC 3339 in UTC, as PostHog's API writes times.
pub fn iso(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map_or_else(|_| String::new(), |time| time.to_string())
}

/// Escapes `%`, `_` and `\` for a `LIKE … ESCAPE '\'` pattern.
pub fn escape_like(text: &str) -> String {
    text.replace('\\', "\\\\")
        .replace('%', "\\%")
        .replace('_', "\\_")
}
