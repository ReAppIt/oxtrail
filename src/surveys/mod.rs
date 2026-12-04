//! Surveys (docs/compat/surveys.md): their API, what the SDKs fetch, the rows intake keeps, and the results.

pub mod api;
mod html;
pub mod public;
mod results;
mod validate;

pub use results::MAX_RESULT_EVENTS;

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use serde_json::value::RawValue;
use serde_json::{Map, Value};
use toasty::stmt::{Type, Value as Cell};
use toasty_core::schema::db::Type as Column;

use crate::persons::PersonStep;

/// Surveys a project keeps, archived ones included.
pub const MAX_SURVEYS: usize = 1_000;
/// Surveys of a project running at once: every SDK downloads all of them.
pub const MAX_RUNNING: usize = 50;
/// Bytes of a survey's questions, conditions, appearance and translations, as JSON.
pub const MAX_SURVEY_BYTES: usize = 64 * 1024;
/// The largest `responses_limit`.
pub const MAX_RESPONSES_LIMIT: i64 = 100_000;
/// Bytes of `$survey_response…` properties a row keeps; an answer that would pass it is left out.
pub const MAX_ANSWERS_BYTES: usize = 64 * 1024;
/// Bytes of a `$survey_submission_id` kept, cut at a character boundary.
pub const MAX_SUBMISSION: usize = 200;
/// Bytes of running surveys the cache holds before it starts over.
const MAX_CACHE_BYTES: usize = 64 << 20;
/// Rows of one insert statement.
const INSERT_ROWS: usize = 500;

/// The person property `survey shown` sets.
const LAST_SEEN: &str = "$survey_last_seen_date";

/// Each survey event intake keeps a row of, and the row's `kind`.
const KINDS: [(&str, &str); 4] = [
    ("survey shown", "shown"),
    ("survey sent", "sent"),
    ("survey dismissed", "dismissed"),
    ("survey abandoned", "abandoned"),
];

/// UTC with exactly three fraction digits, the one date form every SDK decodes (posthog-ios refuses others).
pub fn iso3(ms: i64) -> String {
    jiff::Timestamp::from_millisecond(ms).map_or_else(
        |_| String::new(),
        |time| time.strftime("%Y-%m-%dT%H:%M:%S%.3fZ").to_string(),
    )
}

/// PostHog's ingestion step: `survey shown` sets `$survey_last_seen_date` unless its own `$set` names it.
pub fn last_seen(event: &str, person: &mut PersonStep, timestamp_ms: i64) {
    if event != "survey shown" {
        return;
    }
    if let PersonStep::Process(ops) = person
        && !ops.denied
        && !ops.set.contains_key(LAST_SEEN)
    {
        ops.set_once.remove(LAST_SEEN);
        ops.set
            .insert(LAST_SEEN.into(), Value::String(iso3(timestamp_ms)));
    }
}

/// A survey event's row in `survey_events`.
#[derive(Debug, Clone, PartialEq)]
pub struct Seen {
    pub project_id: uuid::Uuid,
    pub uuid: uuid::Uuid,
    pub survey_id: uuid::Uuid,
    pub kind: &'static str,
    pub timestamp_ms: i64,
    pub distinct_id: String,
    pub submission: String,
    pub iteration: Option<i64>,
    pub completed: Option<bool>,
    pub partially_completed: Option<bool>,
    pub answers: Option<String>,
}

impl Seen {
    /// The row of a survey event whose `$survey_id` is a UUID; `None` for every other event.
    pub fn read(
        project_id: uuid::Uuid,
        uuid: uuid::Uuid,
        event: &str,
        distinct_id: &str,
        timestamp_ms: i64,
        properties: &str,
    ) -> Option<Self> {
        let kind = KINDS.iter().find(|(name, _)| *name == event)?.1;
        let properties: Map<String, Value> = serde_json::from_str(properties).ok()?;
        let survey_id =
            uuid::Uuid::parse_str(properties.get("$survey_id")?.as_str()?.trim()).ok()?;
        let submission = match properties.get("$survey_submission_id") {
            Some(Value::String(id)) if !id.is_empty() => cut(id, MAX_SUBMISSION).to_owned(),
            Some(Value::Number(id)) => id.to_string(),
            _ => uuid.to_string(),
        };
        let flag = |key: &str| match properties.get(key) {
            Some(Value::Bool(flag)) => Some(*flag),
            Some(Value::String(text)) => match text.as_str() {
                "true" => Some(true),
                "false" => Some(false),
                _ => None,
            },
            _ => None,
        };
        let iteration = match properties.get("$survey_iteration") {
            Some(Value::Number(number)) => number.as_i64(),
            Some(Value::String(text)) => text.trim().parse().ok(),
            _ => None,
        };
        Some(Self {
            project_id,
            uuid,
            survey_id,
            kind,
            timestamp_ms,
            distinct_id: distinct_id.to_owned(),
            submission,
            iteration,
            completed: (kind == "sent")
                .then(|| flag("$survey_completed"))
                .flatten(),
            partially_completed: matches!(kind, "dismissed" | "abandoned")
                .then(|| flag("$survey_partially_completed"))
                .flatten(),
            answers: answers(&properties),
        })
    }

    /// Bytes it adds to the writer's transaction.
    pub fn weight(&self) -> usize {
        128 + self.distinct_id.len()
            + self.submission.len()
            + self.answers.as_ref().map_or(0, String::len)
    }
}

/// `text` cut to at most `bytes`, at a character boundary.
fn cut(text: &str, bytes: usize) -> &str {
    let mut end = text.len().min(bytes);
    while !text.is_char_boundary(end) {
        end -= 1;
    }
    &text[..end]
}

/// The event's `$survey_response…` properties as a JSON object, up to [`MAX_ANSWERS_BYTES`].
fn answers(properties: &Map<String, Value>) -> Option<String> {
    let mut kept = Map::new();
    let mut bytes = 2;
    for (key, value) in properties {
        if !key.starts_with("$survey_response") {
            continue;
        }
        let value = match value {
            Value::String(_) | Value::Number(_) | Value::Bool(_) => value.clone(),
            Value::Array(items) => Value::Array(
                items
                    .iter()
                    .filter(|item| item.is_string() || item.is_number())
                    .cloned()
                    .collect(),
            ),
            _ => continue,
        };
        let size = key.len() + value.to_string().len() + 4;
        if bytes + size <= MAX_ANSWERS_BYTES {
            bytes += size;
            kept.insert(key.clone(), value);
        }
    }
    (!kept.is_empty()).then(|| Value::Object(kept).to_string())
}

/// What the writer needs of a survey a row names.
struct Named {
    /// `responses_limit` of a survey still running.
    limit: Option<i64>,
}

/// The responses limit and end of the survey a row names, by its key.
const LIMIT_OF: &str = "SELECT responses_limit, end_date_ms FROM surveys INDEXED BY sqlite_autoindex_surveys_1 \
     WHERE project_id = ?1 AND id = ?2";

/// The submissions sent to a survey, as PostHog's responses limit counts them.
const SENT: &str = "SELECT count(DISTINCT submission) FROM survey_events \
     INDEXED BY index_survey_events_by_project_id_and_survey_id_and_kind_and_timestamp_ms WHERE project_id = ?1 AND survey_id = ?2 AND kind = 'sent'";

/// Ends a running survey that reached its responses limit, as PostHog's periodic task does.
const ENDED: &str = "UPDATE surveys INDEXED BY sqlite_autoindex_surveys_1 SET end_date_ms = ?3, responses_limit = NULL \
     WHERE project_id = ?1 AND id = ?2 AND end_date_ms IS NULL";

/// Writes the `rows` that name a survey of their project, and stops each survey that reached its responses limit;
/// returns the projects whose running surveys changed.
pub async fn store(
    executor: &mut dyn toasty::Executor,
    rows: &[Seen],
    now_ms: i64,
) -> toasty::Result<Vec<uuid::Uuid>> {
    let mut named: HashMap<(uuid::Uuid, uuid::Uuid), Option<Named>> = HashMap::new();
    for row in rows {
        let key = (row.project_id, row.survey_id);
        if named.contains_key(&key) {
            continue;
        }
        let found = toasty::sql::query(LIMIT_OF)
            .bind(row.project_id.as_bytes().to_vec())
            .bind(row.survey_id.as_bytes().to_vec())
            .column_types([Type::I64, Type::I64])
            .exec(executor)
            .await?;
        let survey = found.first().map(|found| match found {
            Cell::Record(record) => match (record.fields.first(), record.fields.get(1)) {
                (Some(Cell::I64(limit)), Some(Cell::Null) | None) => Named {
                    limit: Some(*limit),
                },
                _ => Named { limit: None },
            },
            _ => Named { limit: None },
        });
        named.insert(key, survey);
    }
    let kept: Vec<&Seen> = rows
        .iter()
        .filter(|row| matches!(named.get(&(row.project_id, row.survey_id)), Some(Some(_))))
        .collect();
    for chunk in kept.chunks(INSERT_ROWS) {
        insert(executor, chunk).await?;
    }
    let mut changed = Vec::new();
    for ((project, survey), found) in named {
        let Some(Named { limit: Some(limit) }) = found else {
            continue;
        };
        if !kept
            .iter()
            .any(|row| row.project_id == project && row.survey_id == survey && row.kind == "sent")
        {
            continue;
        }
        let counted = toasty::sql::query(SENT)
            .bind(project.as_bytes().to_vec())
            .bind(survey.as_bytes().to_vec())
            .column_types([Type::I64])
            .exec(executor)
            .await?;
        let count = match counted.first() {
            Some(Cell::Record(record)) => match record.fields.first() {
                Some(Cell::I64(count)) => *count,
                _ => 0,
            },
            _ => 0,
        };
        if count >= limit {
            toasty::sql::statement(ENDED)
                .bind(project.as_bytes().to_vec())
                .bind(survey.as_bytes().to_vec())
                .bind(now_ms)
                .exec(executor)
                .await?;
            changed.push(project);
        }
    }
    Ok(changed)
}

async fn insert(executor: &mut dyn toasty::Executor, rows: &[&Seen]) -> toasty::Result<()> {
    const WIDTH: usize = 11;
    let marks: Vec<String> = (0..rows.len())
        .map(|row| {
            let columns: Vec<String> = (1..=WIDTH)
                .map(|column| format!("?{}", row * WIDTH + column))
                .collect();
            format!("({})", columns.join(", "))
        })
        .collect();
    let mut statement = toasty::sql::statement(format!(
        "INSERT INTO survey_events (project_id, uuid, survey_id, kind, timestamp_ms, distinct_id, submission, \
         iteration, completed, partially_completed, answers) VALUES {} ON CONFLICT (project_id, uuid) DO NOTHING",
        marks.join(", ")
    ));
    for row in rows {
        statement = statement
            .bind(row.project_id.as_bytes().to_vec())
            .bind(row.uuid.as_bytes().to_vec())
            .bind(row.survey_id.as_bytes().to_vec())
            .bind(row.kind)
            .bind(row.timestamp_ms)
            .bind(row.distinct_id.clone())
            .bind(row.submission.clone());
        statement = match row.iteration {
            Some(iteration) => statement.bind(iteration),
            None => statement.bind_typed(Cell::Null, Column::Integer(8)),
        };
        for flag in [row.completed, row.partially_completed] {
            statement = match flag {
                Some(flag) => statement.bind(flag),
                None => statement.bind_typed(Cell::Null, Column::Boolean),
            };
        }
        statement = match &row.answers {
            Some(answers) => statement.bind(answers.clone()),
            None => statement.bind_typed(Cell::Null, Column::Text),
        };
    }
    statement.exec(executor).await.map(drop)
}

/// Each project's running surveys as the SDKs fetch them, built on first use after a change.
#[derive(Default)]
pub struct Cache {
    entries: Mutex<HashMap<uuid::Uuid, Arc<Running>>>,
    /// Bumped by every [`Cache::forget`], so a build that raced it isn't kept.
    changes: AtomicU64,
    /// One build at a time: concurrent first requests wait for it instead of each reading.
    building: tokio::sync::Mutex<()>,
}

/// A project's running surveys, in the order the SDKs break ties by.
pub struct Running {
    /// The JSON array of docs/compat/surveys.md §2.
    pub json: Box<RawValue>,
    pub count: usize,
}

impl Cache {
    /// Drops what is kept of `project`, after any change to its surveys.
    pub fn forget(&self, project: uuid::Uuid) {
        self.changes.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut entries) = self.entries.lock() {
            entries.remove(&project);
        }
    }

    fn kept(&self, project: uuid::Uuid) -> Option<Arc<Running>> {
        self.entries.lock().ok()?.get(&project).cloned()
    }

    /// The running surveys of `project`, from memory or one statement.
    pub async fn running(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
    ) -> toasty::Result<Arc<Running>> {
        if let Some(running) = self.kept(project) {
            return Ok(running);
        }
        let _building = self.building.lock().await;
        if let Some(running) = self.kept(project) {
            return Ok(running);
        }
        let changes = self.changes.load(Ordering::SeqCst);
        let running = Arc::new(public::load(db, project).await?);
        if let Ok(mut entries) = self.entries.lock()
            && self.changes.load(Ordering::SeqCst) == changes
        {
            keep(&mut entries, project, running.clone());
        }
        Ok(running)
    }
}

/// Keeps `running` for `project`, after dropping every entry when they would hold more than [`MAX_CACHE_BYTES`].
fn keep(
    entries: &mut HashMap<uuid::Uuid, Arc<Running>>,
    project: uuid::Uuid,
    running: Arc<Running>,
) {
    entries.remove(&project);
    let held: usize = entries.values().map(|kept| kept.json.get().len()).sum();
    if held + running.json.get().len() > MAX_CACHE_BYTES {
        entries.clear();
    }
    entries.insert(project, running);
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Running surveys whose JSON is exactly `bytes` long.
    fn sized(bytes: usize) -> Arc<Running> {
        let text = match bytes {
            1 => "0".to_owned(),
            _ => format!("\"{}\"", "x".repeat(bytes - 2)),
        };
        let json = RawValue::from_string(text).expect("valid JSON");
        assert_eq!(json.get().len(), bytes);
        Arc::new(Running { json, count: 1 })
    }

    #[test]
    fn the_cache_keeps_sixty_four_mebibytes_and_starts_over_past_them() {
        let mut entries = HashMap::new();
        let [a, b, c, d] = std::array::from_fn(|_| uuid::Uuid::now_v7());
        keep(&mut entries, a, sized(MAX_CACHE_BYTES / 2));
        keep(&mut entries, b, sized(MAX_CACHE_BYTES / 2 - 1));
        keep(&mut entries, c, sized(1));
        let held: usize = entries.values().map(|kept| kept.json.get().len()).sum();
        assert_eq!(
            (entries.len(), held),
            (3, MAX_CACHE_BYTES),
            "exactly the bound is kept"
        );
        keep(&mut entries, c, sized(1));
        assert_eq!(
            entries.len(),
            3,
            "a project kept again replaces its own bytes"
        );
        keep(&mut entries, d, sized(1));
        assert_eq!(
            entries.keys().copied().collect::<Vec<_>>(),
            [d],
            "one byte past the bound starts over"
        );
    }

    #[test]
    fn dates_have_three_fraction_digits() {
        assert_eq!(iso3(1_764_669_600_000), "2025-12-02T10:00:00.000Z");
        assert_eq!(iso3(1_764_669_600_500), "2025-12-02T10:00:00.500Z");
        assert_eq!(iso3(1_764_669_600_007), "2025-12-02T10:00:00.007Z");
    }

    #[test]
    fn rows_keep_survey_fields_and_answers() {
        let (project, uuid, survey) = (
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
            uuid::Uuid::now_v7(),
        );
        let properties = serde_json::json!({
            "$survey_id": survey.to_string(),
            "$survey_submission_id": "s1",
            "$survey_completed": true,
            "$survey_iteration": 2,
            "$survey_response_q1": 4,
            "$survey_response": "4",
            "$survey_response_q2": ["a", "b", {"x": 1}],
            "$survey_responded/x": true,
            "$survey_response_q3": {"nested": true},
        })
        .to_string();
        let row = Seen::read(project, uuid, "survey sent", "d", 5, &properties).unwrap();
        assert_eq!((row.kind, row.submission.as_str()), ("sent", "s1"));
        assert_eq!(
            (row.completed, row.partially_completed, row.iteration),
            (Some(true), None, Some(2))
        );
        let answers: Value = serde_json::from_str(row.answers.as_deref().unwrap()).unwrap();
        assert_eq!(
            answers,
            serde_json::json!({"$survey_response": "4", "$survey_response_q1": 4, "$survey_response_q2": ["a", "b"]})
        );
        let shown = serde_json::json!({"$survey_id": survey.to_string()}).to_string();
        let row = Seen::read(project, uuid, "survey shown", "d", 5, &shown).unwrap();
        assert_eq!((row.submission, row.answers), (uuid.to_string(), None));
        let bad = serde_json::json!({"$survey_id": "not-a-uuid"}).to_string();
        assert_eq!(
            Seen::read(project, uuid, "survey shown", "d", 5, &bad),
            None
        );
        assert_eq!(Seen::read(project, uuid, "$pageview", "d", 5, &shown), None);
    }

    #[test]
    fn answers_stop_at_their_bound() {
        let mut properties = Map::new();
        for key in ["$survey_response_a", "$survey_response_b"] {
            properties.insert(key.into(), Value::String("x".repeat(MAX_ANSWERS_BYTES / 2)));
        }
        properties.insert("$survey_response_c".into(), Value::String("y".into()));
        let kept: Map<String, Value> =
            serde_json::from_str(&answers(&properties).unwrap()).unwrap();
        assert!(kept.contains_key("$survey_response_a") && kept.contains_key("$survey_response_c"));
        assert!(!kept.contains_key("$survey_response_b"));
    }
}
