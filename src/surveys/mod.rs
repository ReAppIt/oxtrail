//! Surveys (docs/compat/surveys.md): their API, what the SDKs fetch, the rows intake keeps, and the results.

pub mod api;
mod cache;
mod html;
pub mod public;
mod results;
mod validate;

pub use cache::{Array, Cache, MAX_ANSWER_BYTES, Running};
pub use results::{MAX_RESULT_BYTES, MAX_RESULT_EVENTS};

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};
use sha2::{Digest, Sha256};
use toasty::stmt::{Type, Value as Cell};
use toasty_core::schema::db::Type as Column;

use crate::persons::PersonStep;
use validate::{MAX_CHOICES, MAX_QUESTION_ID};

/// Surveys a project keeps, archived ones included.
pub const MAX_SURVEYS: usize = 1_000;
/// Surveys of a project running at once: every SDK downloads all of them.
pub const MAX_RUNNING: usize = 50;
/// Bytes of a survey's questions, conditions, appearance and translations, as JSON.
pub const MAX_SURVEY_BYTES: usize = 64 * 1024;
/// The largest `responses_limit`.
pub const MAX_RESPONSES_LIMIT: i64 = 100_000;
/// Bytes of answers a row keeps, as JSON; an answer that would pass it is left out.
pub const MAX_ANSWERS_BYTES: usize = 16 * 1024;
/// Bytes of a `$survey_submission_id` kept; a longer one keeps a cut prefix and its hash.
pub const MAX_SUBMISSION: usize = 200;
/// Bytes of a project's running surveys' texts the SDKs are served: names, questions, conditions, appearance and
/// translations.
pub const MAX_RUNNING_BYTES: usize = 1 << 20;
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

/// PostHog's ingestion step: `survey shown` sets `$survey_last_seen_date` in the person's and the event's own `$set`,
/// unless that `$set` names it or isn't an object.
pub fn last_seen(
    event: &str,
    properties: &mut Map<String, Value>,
    person: &mut PersonStep,
    timestamp_ms: i64,
) {
    if event != "survey shown" {
        return;
    }
    let PersonStep::Process(ops) = person else {
        return;
    };
    let set = properties
        .entry("$set")
        .or_insert_with(|| Value::Object(Map::new()));
    let Value::Object(set) = set else {
        return;
    };
    if set.contains_key(LAST_SEEN) {
        return;
    }
    let date = Value::String(iso3(timestamp_ms));
    set.insert(LAST_SEEN.into(), date.clone());
    if !ops.denied {
        ops.set_once.remove(LAST_SEEN);
        ops.set.insert(LAST_SEEN.into(), date);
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
    /// The answers a question could read; [`store`] keeps those of the survey's questions.
    pub answers: Option<Map<String, Value>>,
    /// Bytes of `answers` as JSON.
    answers_bytes: usize,
}

impl Seen {
    /// The row of a survey event whose `$survey_id` is a survey id as PostHog writes one; `None` for every other.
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
        let text = properties.get("$survey_id")?.as_str()?;
        let survey_id = uuid::Uuid::parse_str(text)
            .ok()
            .filter(|id| id.to_string() == text)?;
        let submission = match properties.get("$survey_submission_id") {
            Some(Value::String(id)) if !id.is_empty() => submission(id),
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
        let (answers, answers_bytes) = answers(&properties);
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
            answers,
            answers_bytes,
        })
    }

    /// Bytes it adds to the writer's transaction.
    pub fn weight(&self) -> usize {
        128 + self.distinct_id.len() + self.submission.len() + self.answers_bytes
    }

    /// One of PostHog's response events: a `survey sent`, or a dismissal or abandonment that answered something.
    fn is_response(&self) -> bool {
        self.kind == "sent"
            || matches!(self.kind, "dismissed" | "abandoned")
                && self.partially_completed == Some(true)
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

/// `$survey_submission_id` as kept: whole up to [`MAX_SUBMISSION`] bytes, else a cut prefix and the whole's SHA-256.
fn submission(id: &str) -> String {
    if id.len() <= MAX_SUBMISSION {
        return id.to_owned();
    }
    let digest = Sha256::digest(id.as_bytes());
    let hex: String = digest.iter().map(|byte| format!("{byte:02x}")).collect();
    format!(
        "{}…{hex}",
        cut(id, MAX_SUBMISSION - hex.len() - '…'.len_utf8())
    )
}

/// The event's properties a question could read as an answer, up to [`MAX_ANSWERS_BYTES`], and their bytes: texts but
/// `""`, numbers, and lists of at most [`MAX_CHOICES`] texts or numbers, at `$survey_response` or
/// `$survey_response_<suffix>` with a suffix no longer than a question id.
fn answers(properties: &Map<String, Value>) -> (Option<Map<String, Value>>, usize) {
    let mut kept = Map::new();
    let mut bytes = 1;
    for (key, value) in properties {
        let Some(suffix) = key.strip_prefix("$survey_response") else {
            continue;
        };
        if !suffix.is_empty()
            && suffix
                .strip_prefix('_')
                .is_none_or(|id| id.is_empty() || id.chars().count() > MAX_QUESTION_ID)
        {
            continue;
        }
        let value = match value {
            Value::String(text) if !text.is_empty() => value.clone(),
            Value::Number(_) => value.clone(),
            Value::Array(items) => {
                let items: Vec<Value> = items
                    .iter()
                    .filter(|item| item.is_string() || item.is_number())
                    .take(MAX_CHOICES)
                    .cloned()
                    .collect();
                if items.is_empty() {
                    continue;
                }
                Value::Array(items)
            }
            _ => continue,
        };
        let size = Value::from(key.as_str()).to_string().len() + value.to_string().len() + 2;
        if bytes + size <= MAX_ANSWERS_BYTES {
            bytes += size;
            kept.insert(key.clone(), value);
        }
    }
    if kept.is_empty() {
        return (None, 0);
    }
    (Some(kept), bytes)
}

/// The answer keys a survey's `questions` read: `$survey_response` (the first), `$survey_response_<index>` (the
/// others) and `$survey_response_<id>`.
fn answer_keys(questions: &str) -> HashSet<String> {
    let questions: Vec<Value> = serde_json::from_str(questions).unwrap_or_default();
    let mut keys = HashSet::from(["$survey_response".to_owned()]);
    for (index, question) in questions.iter().enumerate() {
        if index > 0 {
            keys.insert(format!("$survey_response_{index}"));
        }
        if let Some(id) = question
            .get("id")
            .and_then(Value::as_str)
            .filter(|id| !id.is_empty())
        {
            keys.insert(format!("$survey_response_{id}"));
        }
    }
    keys
}

/// What the writer needs of a survey a row names.
struct Named {
    /// `responses_limit` of a survey still running.
    limit: Option<i64>,
    /// Submissions sent so far.
    submissions: i64,
    /// The answer keys its questions read, when a row of the batch has answers.
    keys: Option<HashSet<String>>,
}

/// The survey a row names, by its key; `?3` asks for its questions.
const NAMED: &str = "SELECT responses_limit, end_date_ms, submissions, CASE WHEN ?3 THEN questions END FROM surveys \
     INDEXED BY sqlite_autoindex_surveys_1 WHERE project_id = ?1 AND id = ?2";

/// Ends a running survey that reached its responses limit, as PostHog's periodic task does.
const ENDED: &str = "UPDATE surveys INDEXED BY sqlite_autoindex_surveys_1 SET end_date_ms = ?3, responses_limit = NULL \
     WHERE project_id = ?1 AND id = ?2 AND end_date_ms IS NULL";

/// Adds `?3` sent submissions to a survey's count.
const COUNTED: &str = "UPDATE surveys INDEXED BY sqlite_autoindex_surveys_1 SET submissions = coalesce(submissions, 0) + ?3 \
     WHERE project_id = ?1 AND id = ?2";

/// Writes the `rows` that name a survey of their project, keeping only the answers its questions read; keeps each
/// submission's latest response; stops each survey that reached its responses limit; returns the projects whose
/// running surveys changed.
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
        let answered = rows
            .iter()
            .any(|other| (other.project_id, other.survey_id) == key && other.answers.is_some());
        let found = toasty::sql::query(NAMED)
            .bind(row.project_id.as_bytes().to_vec())
            .bind(row.survey_id.as_bytes().to_vec())
            .bind(answered)
            .column_types([Type::I64, Type::I64, Type::I64, Type::String])
            .exec(executor)
            .await?;
        let survey = found.first().map(|found| {
            let field = |at: usize| match found {
                Cell::Record(record) => record.fields.get(at).cloned().unwrap_or(Cell::Null),
                _ => Cell::Null,
            };
            Named {
                limit: match (field(0), field(1)) {
                    (Cell::I64(limit), Cell::Null) => Some(limit),
                    _ => None,
                },
                submissions: match field(2) {
                    Cell::I64(count) => count,
                    _ => 0,
                },
                keys: match field(3) {
                    Cell::String(questions) => Some(answer_keys(&questions)),
                    _ => None,
                },
            }
        });
        named.insert(key, survey);
    }
    let kept: Vec<Seen> = rows
        .iter()
        .filter_map(|row| {
            let Some(Some(survey)) = named.get(&(row.project_id, row.survey_id)) else {
                return None;
            };
            let mut row = row.clone();
            if let (Some(answers), Some(keys)) = (&mut row.answers, &survey.keys) {
                answers.retain(|key, _| keys.contains(key));
                if answers.is_empty() {
                    row.answers = None;
                }
            }
            Some(row)
        })
        .collect();
    for chunk in kept.chunks(INSERT_ROWS) {
        insert(executor, chunk).await?;
    }
    let mut changed = Vec::new();
    for ((project, survey), found) in named {
        let Some(found) = found else {
            continue;
        };
        let responses: Vec<&Seen> = kept
            .iter()
            .filter(|row| row.project_id == project && row.survey_id == survey && row.is_response())
            .collect();
        for chunk in responses.chunks(INSERT_ROWS) {
            latest(executor, chunk).await?;
        }
        let sent: HashSet<&str> = responses
            .iter()
            .filter(|row| row.kind == "sent")
            .map(|row| row.submission.as_str())
            .collect();
        let sent: Vec<&str> = sent.into_iter().collect();
        let mut new = 0;
        for chunk in sent.chunks(INSERT_ROWS) {
            new += mark_sent(executor, project, survey, chunk).await?;
        }
        if new == 0 {
            continue;
        }
        toasty::sql::statement(COUNTED)
            .bind(project.as_bytes().to_vec())
            .bind(survey.as_bytes().to_vec())
            .bind(new as i64)
            .exec(executor)
            .await?;
        if let Some(limit) = found.limit
            && found.submissions + new as i64 >= limit
        {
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

/// Keeps each row's submission with its latest response event, by time then uuid.
async fn latest(executor: &mut dyn toasty::Executor, rows: &[&Seen]) -> toasty::Result<()> {
    let mut statement = toasty::sql::statement(latest_sql(rows.len()));
    for row in rows {
        statement = statement
            .bind(row.project_id.as_bytes().to_vec())
            .bind(row.survey_id.as_bytes().to_vec())
            .bind(row.submission.clone())
            .bind(row.timestamp_ms)
            .bind(row.uuid.as_bytes().to_vec());
    }
    statement.exec(executor).await.map(drop)
}

/// Upserts `rows` submissions, each keeping its latest response by time then uuid.
fn latest_sql(rows: usize) -> String {
    const WIDTH: usize = 5;
    let marks: Vec<String> = (0..rows)
        .map(|row| {
            let at = row * WIDTH;
            format!(
                "(?{}, ?{}, ?{}, ?{}, ?{}, 0)",
                at + 1,
                at + 2,
                at + 3,
                at + 4,
                at + 5
            )
        })
        .collect();
    format!(
        "INSERT INTO survey_submissions (project_id, survey_id, submission, latest_ms, latest_uuid, sent) VALUES {} \
         ON CONFLICT (project_id, survey_id, submission) DO UPDATE SET latest_ms = excluded.latest_ms, \
         latest_uuid = excluded.latest_uuid WHERE excluded.latest_ms > survey_submissions.latest_ms \
         OR excluded.latest_ms = survey_submissions.latest_ms AND excluded.latest_uuid > survey_submissions.latest_uuid",
        marks.join(", ")
    )
}

/// Marks `?3` onwards, `submissions` of them, sent where they were not yet.
fn sent_sql(submissions: usize) -> String {
    let marks: Vec<String> = (0..submissions).map(|at| format!("?{}", at + 3)).collect();
    format!(
        "UPDATE survey_submissions SET sent = 1 WHERE project_id = ?1 AND survey_id = ?2 AND NOT sent \
         AND submission IN ({})",
        marks.join(", ")
    )
}

/// Marks `submissions` of a survey sent; returns how many were not yet.
async fn mark_sent(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    survey: uuid::Uuid,
    submissions: &[&str],
) -> toasty::Result<u64> {
    let mut statement = toasty::sql::statement(sent_sql(submissions.len()))
        .bind(project.as_bytes().to_vec())
        .bind(survey.as_bytes().to_vec());
    for submission in submissions {
        statement = statement.bind(submission.to_string());
    }
    statement.exec(executor).await
}

async fn insert(executor: &mut dyn toasty::Executor, rows: &[Seen]) -> toasty::Result<()> {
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
            Some(answers) => statement.bind(Value::Object(answers.clone()).to_string()),
            None => statement.bind_typed(Cell::Null, Column::Text),
        };
    }
    statement.exec(executor).await.map(drop)
}

#[cfg(test)]
mod tests {
    use super::*;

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
            "$survey_response_q4": true,
            "$survey_response_q5": "",
        })
        .to_string();
        let row = Seen::read(project, uuid, "survey sent", "d", 5, &properties).unwrap();
        assert_eq!((row.kind, row.submission.as_str()), ("sent", "s1"));
        assert_eq!(
            (row.completed, row.partially_completed, row.iteration),
            (Some(true), None, Some(2))
        );
        assert_eq!(
            Value::Object(row.answers.clone().unwrap()),
            serde_json::json!({"$survey_response": "4", "$survey_response_q1": 4, "$survey_response_q2": ["a", "b"]})
        );
        let shown = serde_json::json!({"$survey_id": survey.to_string()}).to_string();
        let row = Seen::read(project, uuid, "survey shown", "d", 5, &shown).unwrap();
        assert_eq!((row.submission, row.answers), (uuid.to_string(), None));
        for bad in [
            "not-a-uuid".to_owned(),
            survey.to_string().to_uppercase(),
            survey.simple().to_string(),
            format!("{{{survey}}}"),
        ] {
            let bad = serde_json::json!({ "$survey_id": bad }).to_string();
            assert_eq!(
                Seen::read(project, uuid, "survey shown", "d", 5, &bad),
                None,
                "{bad}"
            );
        }
        assert_eq!(Seen::read(project, uuid, "$pageview", "d", 5, &shown), None);
    }

    #[test]
    fn answers_hold_at_their_bound_and_drop_one_byte_past() {
        let blank = serde_json::json!({ "$survey_response": "" })
            .to_string()
            .len();
        let at = |length: usize| {
            let properties = Map::from_iter([(
                "$survey_response".to_owned(),
                Value::from("x".repeat(length)),
            )]);
            answers(&properties)
        };
        let (kept, bytes) = at(MAX_ANSWERS_BYTES - blank);
        assert!(kept.is_some());
        assert_eq!(bytes, MAX_ANSWERS_BYTES);
        assert_eq!(at(MAX_ANSWERS_BYTES - blank + 1), (None, 0));
        let id = |length: usize| format!("$survey_response_{}", "q".repeat(length));
        let properties = Map::from_iter([
            (id(MAX_QUESTION_ID), Value::from("x")),
            (id(MAX_QUESTION_ID + 1), Value::from("x")),
        ]);
        let kept = answers(&properties).0.unwrap();
        assert!(
            kept.contains_key(&id(MAX_QUESTION_ID)) && !kept.contains_key(&id(MAX_QUESTION_ID + 1))
        );
    }

    #[test]
    fn answers_stop_at_their_bound() {
        let mut properties = Map::new();
        for key in ["$survey_response_a", "$survey_response_b"] {
            properties.insert(key.into(), Value::String("x".repeat(MAX_ANSWERS_BYTES / 2)));
        }
        properties.insert("$survey_response_c".into(), Value::String("y".into()));
        let (kept, bytes) = answers(&properties);
        let kept = kept.unwrap();
        assert!(kept.contains_key("$survey_response_a") && kept.contains_key("$survey_response_c"));
        assert!(!kept.contains_key("$survey_response_b"));
        assert_eq!(bytes, Value::Object(kept).to_string().len());
        let list: Vec<Value> = (0..MAX_CHOICES + 1).map(Value::from).collect();
        let long_id = format!("$survey_response_{}", "q".repeat(MAX_QUESTION_ID + 1));
        let properties = Map::from_iter([
            ("$survey_response_list".to_owned(), Value::Array(list)),
            (long_id.clone(), Value::from("x")),
        ]);
        let kept = answers(&properties).0.unwrap();
        assert_eq!(
            kept["$survey_response_list"].as_array().unwrap().len(),
            MAX_CHOICES
        );
        assert!(!kept.contains_key(&long_id));
    }

    #[test]
    fn a_long_submission_id_keeps_its_identity() {
        let long = "s".repeat(MAX_SUBMISSION + 1);
        let other = format!("{}t", "s".repeat(MAX_SUBMISSION));
        assert_eq!(
            submission(&"s".repeat(MAX_SUBMISSION)),
            "s".repeat(MAX_SUBMISSION)
        );
        assert!(submission(&long).len() <= MAX_SUBMISSION);
        assert_ne!(submission(&long), submission(&other));
        assert_eq!(submission(&long), submission(&long.clone()));
    }
}
