//! Adapted from PostHog's survey results (`products/surveys/backend/responses/{stats,fetch_rows,per_question_stats}.py`,
//! MIT), see THIRD_PARTY_NOTICES.md. Shown and plain dismissed rows are counted in SQL; response rows are read under
//! a bound on their number and bytes, counted before any is held, and folded in Rust as PostHog's queries fold them.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::ops::Range;
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use crate::api::rows::{Binds, Row, iso};

/// Response rows one results request holds; past it, the request asks for a shorter range.
pub const MAX_RESULT_EVENTS: usize = 100_000;
/// Bytes of the response rows one results request holds: their texts, and [`ROW_BYTES`] for each row.
pub const MAX_RESULT_BYTES: usize = 64 << 20;
/// What one response row costs held, besides its texts.
const ROW_BYTES: usize = 256;
/// Values one question's distribution lists, the most frequent first, as PostHog's.
const MAX_DISTRIBUTION: usize = 200;
const INDEX: &str = "index_survey_events_by_project_id_and_survey_id_and_kind_and_timestamp_ms";
/// PostHog's response events: a `survey sent`, or a dismissal or abandonment that answered something.
const RESPONSE_KINDS: [(&str, &str); 3] = [
    ("sent", ""),
    ("dismissed", " AND e.partially_completed"),
    ("abandoned", " AND e.partially_completed"),
];
/// A dismissal that answered nothing.
const PLAIN: &str = " AND NOT coalesce(e.partially_completed, 0)";
/// Whom a row counts for: its distinct id's person now, else the distinct id.
const WHO: &str = "coalesce(d.person_id, 'd:' || e.distinct_id)";
const PERSONS: &str = " LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id";

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Sent,
    Dismissed,
    Abandoned,
}

impl Kind {
    fn read(text: &str) -> Option<Self> {
        Some(match text {
            "sent" => Self::Sent,
            "dismissed" => Self::Dismissed,
            "abandoned" => Self::Abandoned,
            _ => return None,
        })
    }
}

/// One response row as results read it.
#[derive(Debug, Clone)]
pub struct Event {
    pub uuid: uuid::Uuid,
    pub kind: Kind,
    pub at: i64,
    pub distinct_id: String,
    /// The distinct id's person now, when it has one and the read asked for persons.
    pub person: Option<uuid::Uuid>,
    pub survey: uuid::Uuid,
    pub submission: String,
    pub completed: Option<bool>,
    pub iteration: Option<i64>,
    /// The row's answers as stored, a JSON object; parsed one row at a time when a question needs them.
    pub answers: Option<String>,
}

impl Event {
    fn who(&self) -> String {
        self.person.map_or_else(
            || format!("d:{}", self.distinct_id),
            |person| person.to_string(),
        )
    }
}

/// Which rows a result reads.
pub struct Scope {
    /// One survey, or every survey of the project not archived.
    pub survey: Option<uuid::Uuid>,
    pub from_ms: i64,
    pub to_ms: i64,
    /// Leaves out the rows a member archived, as PostHog's `exclude_archived` (one survey only).
    pub exclude_archived: bool,
}

struct Marks {
    survey: Option<String>,
    from: String,
    to: String,
}

pub enum ReadError {
    /// More than [`MAX_RESULT_EVENTS`] response rows.
    TooMany,
    /// Response rows holding more than [`MAX_RESULT_BYTES`].
    TooLarge,
    Database(toasty::Error),
}

impl From<toasty::Error> for ReadError {
    fn from(error: toasty::Error) -> Self {
        Self::Database(error)
    }
}

impl Scope {
    fn marks(&self, binds: &mut Binds) -> Marks {
        Marks {
            survey: self.survey.map(|survey| binds.uuid(survey)),
            from: binds.int(self.from_ms),
            to: binds.int(self.to_ms),
        }
    }

    /// `FROM … WHERE …` of the scope's rows of `kind` that meet `extra`; `persons` joins each row's person as `d`,
    /// `archived` leaves out the archived rows when the scope asks.
    fn rows(
        &self,
        marks: &Marks,
        kind: &str,
        extra: &str,
        persons: bool,
        archived: bool,
    ) -> String {
        let (from, to) = (&marks.from, &marks.to);
        let persons = if persons { PERSONS } else { "" };
        match &marks.survey {
            Some(survey) => {
                let archived = if archived && self.exclude_archived {
                    format!(
                        " AND e.uuid NOT IN (SELECT a.response_uuid FROM survey_archived_responses a \
                         WHERE a.project_id = ?1 AND a.survey_id = {survey})"
                    )
                } else {
                    String::new()
                };
                format!(
                    "FROM survey_events e INDEXED BY {INDEX}{persons} WHERE e.project_id = ?1 AND e.survey_id = {survey} \
                     AND e.kind = '{kind}' AND e.timestamp_ms >= {from} AND e.timestamp_ms <= {to}{extra}{archived}"
                )
            }
            None => format!(
                "FROM surveys s JOIN survey_events e INDEXED BY {INDEX} ON e.project_id = s.project_id \
                 AND e.survey_id = s.id AND e.kind = '{kind}' AND e.timestamp_ms >= {from} AND e.timestamp_ms <= {to}\
                 {persons} WHERE s.project_id = ?1 AND NOT s.archived{extra}"
            ),
        }
    }

    /// The statement counting the scope's shown rows, or its plain dismissals, without holding them.
    pub fn tally_statement(&self, project: uuid::Uuid, dismissed: bool) -> (String, Binds) {
        let mut binds = Binds::new(project);
        let marks = self.marks(&mut binds);
        let (kind, extra) = if dismissed {
            ("dismissed", PLAIN)
        } else {
            ("shown", "")
        };
        let sql = format!(
            "SELECT count(*), min(e.timestamp_ms), max(e.timestamp_ms), count(DISTINCT {WHO}) {}",
            self.rows(&marks, kind, extra, true, true)
        );
        (sql, binds)
    }

    /// Counts of the scope's shown rows, or its plain dismissals.
    pub async fn tally(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
        dismissed: bool,
    ) -> toasty::Result<Tally> {
        let (sql, binds) = self.tally_statement(project, dismissed);
        let rows = binds
            .query(db, &sql, &[Type::I64, Type::I64, Type::I64, Type::I64])
            .await?;
        Ok(rows.first().map_or_else(Tally::default, |row| Tally {
            total: row.int(0),
            first: row.optional_int(1),
            last: row.optional_int(2),
            unique: row.int(3),
        }))
    }

    /// The statement counting the persons who dismissed without answering and also responded.
    pub fn both_statement(&self, project: uuid::Uuid) -> (String, Binds) {
        let mut binds = Binds::new(project);
        let marks = self.marks(&mut binds);
        let responders: Vec<String> = RESPONSE_KINDS
            .iter()
            .map(|(kind, extra)| {
                format!(
                    "SELECT {WHO} {}",
                    self.rows(&marks, kind, extra, true, true)
                )
            })
            .collect();
        let sql = format!(
            "SELECT count(*) FROM (SELECT DISTINCT {WHO} AS who {}) WHERE who IN ({})",
            self.rows(&marks, "dismissed", PLAIN, true, true),
            responders.join(" UNION ALL ")
        );
        (sql, binds)
    }

    /// PostHog's dismissed-and-sent count: persons with a plain dismissal and a response in the scope.
    pub async fn both(&self, db: &toasty::Db, project: uuid::Uuid) -> toasty::Result<i64> {
        let (sql, binds) = self.both_statement(project);
        let rows = binds.query(db, &sql, &[Type::I64]).await?;
        Ok(rows.first().map_or(0, |row| row.int(0)))
    }

    /// The statements that size and then read the scope's response rows, every archived one included.
    pub fn response_statements(
        &self,
        project: uuid::Uuid,
        persons: bool,
        answers: bool,
    ) -> [(String, Binds); 2] {
        let mut binds = Binds::new(project);
        let marks = self.marks(&mut binds);
        let limit = binds.int(MAX_RESULT_EVENTS as i64 + 1);
        let branches = |select: &str| -> String {
            RESPONSE_KINDS
                .iter()
                .map(|(kind, extra)| {
                    format!(
                        "SELECT {select} {}",
                        self.rows(&marks, kind, extra, persons, false)
                    )
                })
                .collect::<Vec<_>>()
                .join(" UNION ALL ")
        };
        let answers_bytes = if answers {
            " + coalesce(octet_length(e.answers), 0)"
        } else {
            ""
        };
        let size = format!(
            "SELECT count(*), coalesce(sum(bytes), 0) FROM ({} LIMIT {limit})",
            branches(&format!(
                "octet_length(e.distinct_id) + octet_length(e.submission){answers_bytes} AS bytes"
            ))
        );
        let person = if persons { "d.person_id" } else { "NULL" };
        let answers = if answers { "e.answers" } else { "NULL" };
        let read = format!(
            "{} LIMIT {limit}",
            branches(&format!(
                "e.uuid, e.kind, e.timestamp_ms, e.distinct_id, {person}, e.survey_id, e.submission, e.completed, \
                 e.iteration, {answers}"
            ))
        );
        [(size, binds.clone()), (read, binds)]
    }

    /// The scope's response rows, grouped by submission; refused before any is held past either bound.
    pub async fn responses(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
        persons: bool,
        answers: bool,
    ) -> Result<Responses, ReadError> {
        let [(size, size_binds), (read, read_binds)] =
            self.response_statements(project, persons, answers);
        let sized = size_binds.query(db, &size, &[Type::I64, Type::I64]).await?;
        let (count, bytes) = sized.first().map_or((0, 0), |row| {
            (
                usize::try_from(row.int(0)).unwrap_or(0),
                usize::try_from(row.int(1)).unwrap_or(0),
            )
        });
        if count > MAX_RESULT_EVENTS {
            return Err(ReadError::TooMany);
        }
        let held = bytes.saturating_add(count.saturating_mul(ROW_BYTES));
        if held > MAX_RESULT_BYTES {
            return Err(ReadError::TooLarge);
        }
        let rows = read_binds.query(db, &read, COLUMNS).await?;
        if rows.len() > MAX_RESULT_EVENTS {
            return Err(ReadError::TooMany);
        }
        Ok(Responses::new(rows.into_iter().filter_map(event).collect()))
    }
}

const COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::I64,
    Type::String,
    Type::Bytes,
    Type::Bytes,
    Type::String,
    Type::Bool,
    Type::I64,
    Type::String,
];

fn event(mut row: Row) -> Option<Event> {
    Some(Event {
        uuid: row.uuid(0),
        kind: Kind::read(&row.take_text(1))?,
        at: row.int(2),
        distinct_id: row.take_text(3),
        person: row.optional_uuid(4),
        survey: row.uuid(5),
        submission: row.take_text(6),
        completed: row.optional_flag(7),
        iteration: row.optional_int(8),
        answers: row.take_optional_text(9),
    })
}

/// Counts of one kind of row, as PostHog's `EventStats` before its adjustments.
#[derive(Debug, Default, Clone, Copy, PartialEq)]
pub struct Tally {
    pub total: i64,
    pub unique: i64,
    pub first: Option<i64>,
    pub last: Option<i64>,
}

/// Response rows grouped by survey and submission, each group oldest first.
pub struct Responses {
    events: Vec<Event>,
    groups: Vec<Range<usize>>,
}

impl Responses {
    pub fn new(mut events: Vec<Event>) -> Self {
        events.sort_unstable_by(|a, b| {
            (a.survey, &a.submission, a.at, a.uuid).cmp(&(b.survey, &b.submission, b.at, b.uuid))
        });
        let mut groups = Vec::new();
        let mut start = 0;
        for at in 1..=events.len() {
            if at == events.len()
                || (events[at].survey, &events[at].submission)
                    != (events[start].survey, &events[start].submission)
            {
                groups.push(start..at);
                start = at;
            }
        }
        Self { events, groups }
    }

    fn latest(&self, group: &Range<usize>) -> &Event {
        &self.events[group.end - 1]
    }

    /// Leaves out each submission whose latest response a member archived, as PostHog does.
    pub fn without(&mut self, archived: &HashSet<uuid::Uuid>) {
        if archived.is_empty() {
            return;
        }
        let groups = std::mem::take(&mut self.groups);
        self.groups = groups
            .into_iter()
            .filter(|group| !archived.contains(&self.latest(group).uuid))
            .collect();
    }

    /// The latest answer of each of `questions` across the group's events, newest first: one event parsed at a time.
    fn answers(&self, group: &Range<usize>, questions: &[&Question]) -> Vec<Option<Answer>> {
        let mut found: Vec<Option<Answer>> = questions.iter().map(|_| None).collect();
        let mut left = questions.len();
        for event in self.events[group.clone()].iter().rev() {
            if left == 0 {
                break;
            }
            let Some(Ok(answers)) = event
                .answers
                .as_deref()
                .map(serde_json::from_str::<Map<String, Value>>)
            else {
                continue;
            };
            for (slot, question) in found.iter_mut().zip(questions) {
                if slot.is_none()
                    && let Some(answer) = question.answer(&answers)
                {
                    *slot = Some(answer);
                    left -= 1;
                }
            }
        }
        found
    }

    /// Counts of the latest response of each submission.
    fn sent(&self) -> Tally {
        let mut persons = HashSet::new();
        let mut tally = Tally::default();
        for group in &self.groups {
            let event = self.latest(group);
            tally.total += 1;
            persons.insert(event.who());
            tally.first = Some(tally.first.map_or(event.at, |first| first.min(event.at)));
            tally.last = Some(tally.last.map_or(event.at, |last| last.max(event.at)));
        }
        tally.unique = persons.len() as i64;
        tally
    }
}

/// `round(part / whole * 100, 2)` as Python rounds it: the exact value, half to even.
fn rate(part: i64, whole: i64) -> f64 {
    if whole == 0 {
        return 0.0;
    }
    format!("{:.2}", part as f64 / whole as f64 * 100.0)
        .parse()
        .unwrap_or(0.0)
}

/// `{stats, rates}` of `get_survey_stats`, from the counts of shown and plain dismissed rows, PostHog's
/// dismissed-and-sent count, and the response rows.
pub fn stats(shown: Tally, dismissed: Tally, both: i64, responses: &Responses) -> Value {
    let sent = responses.sent();
    let dismissed = Tally {
        unique: (dismissed.unique - both).max(0),
        ..dismissed
    };
    let entry = |tally: &Tally, only: (i64, i64)| {
        json!({
            "total_count": tally.total,
            "total_count_only_seen": only.0,
            "unique_persons": tally.unique,
            "unique_persons_only_seen": only.1,
            "first_seen": tally.first.map(iso),
            "last_seen": tally.last.map(iso),
        })
    };
    let only_seen = (
        (shown.total - dismissed.total - sent.total).max(0),
        (shown.unique - dismissed.unique - sent.unique).max(0),
    );
    let rates = if shown.total > 0 {
        json!({
            "response_rate": rate(sent.total, shown.total),
            "dismissal_rate": rate(dismissed.total, shown.total),
            "unique_users_response_rate": rate(sent.unique, shown.unique),
            "unique_users_dismissal_rate": rate(dismissed.unique, shown.unique),
        })
    } else {
        zero_rates()
    };
    json!({
        "stats": {
            "survey shown": entry(&shown, only_seen),
            "survey dismissed": entry(&dismissed, (0, 0)),
            "survey sent": entry(&sent, (0, 0)),
        },
        "rates": rates,
    })
}

pub fn zero_rates() -> Value {
    json!({
        "response_rate": 0.0,
        "dismissal_rate": 0.0,
        "unique_users_response_rate": 0.0,
        "unique_users_dismissal_rate": 0.0,
    })
}

/// A question as results name it: its index, and its choices with their translations mapped back.
pub struct Question {
    pub id: String,
    pub index: usize,
    pub text: String,
    pub kind: String,
    choice_map: Option<HashMap<String, String>>,
}

impl Question {
    /// `getSurveyResponse`: the answer at `$survey_response_<id>`, else at the index key; `""` and booleans are none.
    fn answer(&self, answers: &Map<String, Value>) -> Option<Answer> {
        let by_id = (!self.id.is_empty())
            .then(|| answers.get(&format!("$survey_response_{}", self.id)))
            .flatten()
            .and_then(Answer::read);
        by_id.or_else(|| {
            let key = match self.index {
                0 => "$survey_response".to_owned(),
                index => format!("$survey_response_{index}"),
            };
            answers.get(&key).and_then(Answer::read)
        })
    }
}

/// `resolve_question_metadata` with `build_choice_translation_map`: every question, links included.
pub fn questions(stored: &[Value]) -> Vec<Question> {
    stored
        .iter()
        .enumerate()
        .filter_map(|(index, question)| {
            let question = question.as_object()?;
            let text = |key: &str| {
                question
                    .get(key)
                    .and_then(Value::as_str)
                    .unwrap_or_default()
                    .to_owned()
            };
            let kind = Some(text("type"))
                .filter(|kind| !kind.is_empty())
                .unwrap_or_else(|| "open".into());
            let choice_map = matches!(kind.as_str(), "single_choice" | "multiple_choice")
                .then(|| choice_map(question));
            Some(Question {
                id: text("id"),
                index,
                text: text("question"),
                kind,
                choice_map,
            })
        })
        .collect()
}

fn choice_map(question: &Map<String, Value>) -> HashMap<String, String> {
    let mut map = HashMap::new();
    let Some(Value::Array(base)) = question.get("choices") else {
        return map;
    };
    if let Some(Value::Object(translations)) = question.get("translations") {
        for translation in translations.values() {
            let Some(Value::Array(translated)) = translation.get("choices") else {
                continue;
            };
            if translated.len() != base.len() {
                continue;
            }
            for (choice, base) in translated.iter().zip(base) {
                if let (Some(choice), Some(base)) = (choice.as_str(), base.as_str())
                    && !choice.trim().is_empty()
                    && choice != "[Translation needed]"
                {
                    map.insert(choice.to_owned(), base.to_owned());
                }
            }
        }
    }
    for choice in base.iter().filter_map(Value::as_str) {
        map.insert(choice.to_owned(), choice.to_owned());
    }
    map
}

/// An answer: text (numbers as their decimal text), or the choices of a multiple choice.
#[derive(Debug, Clone, PartialEq)]
pub enum Answer {
    Text(String),
    List(Vec<String>),
}

impl Answer {
    /// A value that answers: text but `""`, a number, or a list with a text or number; whitespace still answers.
    fn read(value: &Value) -> Option<Self> {
        let text = |value: &Value| match value {
            Value::String(text) if !text.is_empty() => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            _ => None,
        };
        match value {
            Value::Array(items) => {
                let items: Vec<String> = items.iter().filter_map(text).collect();
                (!items.is_empty()).then_some(Self::List(items))
            }
            value => text(value).map(Self::Text),
        }
    }

    /// PostHog drops an answer whose trim is empty when it counts one or filters by one.
    fn blank(&self) -> bool {
        match self {
            Self::Text(text) => text.trim().is_empty(),
            Self::List(items) => items.iter().all(|item| item.trim().is_empty()),
        }
    }

    pub fn json(&self) -> Value {
        match self {
            Self::Text(text) => Value::String(text.clone()),
            Self::List(items) => Value::from(items.clone()),
        }
    }

    fn number(&self) -> Option<f64> {
        match self {
            Self::Text(text) => text
                .trim()
                .parse::<f64>()
                .ok()
                .filter(|number| number.is_finite()),
            Self::List(_) => None,
        }
    }
}

/// `fetch_per_question_stats`, with a multiple choice counted per selected choice.
pub fn per_question(questions: &[Question], responses: &Responses) -> Vec<Value> {
    let all: Vec<&Question> = questions.iter().collect();
    let mut counts: Vec<BTreeMap<String, i64>> =
        questions.iter().map(|_| BTreeMap::new()).collect();
    let mut answered = vec![0_usize; questions.len()];
    for group in &responses.groups {
        for (at, answer) in responses.answers(group, &all).into_iter().enumerate() {
            let Some(answer) = answer.filter(|answer| !answer.blank()) else {
                continue;
            };
            answered[at] += 1;
            match answer {
                Answer::Text(text) => *counts[at].entry(text).or_default() += 1,
                Answer::List(items) => {
                    let items: HashSet<String> = items
                        .into_iter()
                        .filter(|item| !item.trim().is_empty())
                        .collect();
                    for item in items {
                        *counts[at].entry(item).or_default() += 1;
                    }
                }
            }
        }
    }
    questions
        .iter()
        .zip(counts)
        .zip(answered)
        .map(|((question, counts), answered)| {
            let mut result = json!({
                "question_id": question.id,
                "question_index": question.index,
                "question_text": question.text,
                "question_type": question.kind,
                "response_count": answered,
                "distribution": {},
                "average": null,
            });
            if question.kind == "open" {
                return result;
            }
            let mut ranked: Vec<(String, i64)> = counts.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(MAX_DISTRIBUTION);
            let kept: i64 = ranked.iter().map(|(_, count)| count).sum();
            let mut distribution = Map::new();
            let (mut other, mut sum, mut numeric) = (0, 0.0, 0);
            for (value, count) in ranked {
                let label = match &question.choice_map {
                    Some(map) => match map.get(&value) {
                        Some(base) => base.clone(),
                        None => {
                            other += count;
                            continue;
                        }
                    },
                    None => value,
                };
                if question.kind == "rating"
                    && let Ok(number) = label.parse::<f64>()
                {
                    sum += number * count as f64;
                    numeric += count;
                }
                let total = distribution
                    .get(&label)
                    .and_then(Value::as_i64)
                    .unwrap_or(0)
                    + count;
                distribution.insert(label, Value::from(total));
            }
            if other > 0 {
                distribution.insert("<other>".into(), Value::from(other));
            }
            if question.kind != "multiple_choice" {
                result["response_count"] = Value::from(kept);
            }
            result["distribution"] = Value::Object(distribution);
            if numeric > 0 {
                result["average"] = json!(sum / numeric as f64);
            }
            result
        })
        .collect()
}

/// What the responses list keeps.
pub struct Filters {
    pub question: Option<String>,
    pub score_gte: Option<f64>,
    pub score_lte: Option<f64>,
}

/// One row of the responses list.
pub struct Response {
    pub uuid: uuid::Uuid,
    pub distinct_id: String,
    pub person: Option<uuid::Uuid>,
    pub submitted_at: i64,
    pub iteration: Option<i64>,
    pub outcome: &'static str,
    pub answers: Vec<(usize, Answer)>,
}

/// `completed` when a `survey sent` didn't say it was incomplete, else how its latest event ended it.
fn outcome(events: &[Event]) -> &'static str {
    if events
        .iter()
        .any(|event| event.kind == Kind::Sent && event.completed != Some(false))
    {
        "completed"
    } else if events
        .last()
        .is_some_and(|event| event.kind == Kind::Dismissed)
    {
        "dismissed"
    } else {
        "abandoned"
    }
}

/// `fetch_response_rows`: one row per submission, newest first; and whether more follow the page. Only the page's
/// answers are parsed, unless `question_id` filters the rows by theirs.
pub fn responses(
    questions: &[Question],
    responses: &Responses,
    filters: &Filters,
    offset: usize,
    limit: usize,
) -> (Vec<Response>, bool) {
    let in_scope: Vec<&Question> = questions
        .iter()
        .filter(|question| {
            filters
                .question
                .as_ref()
                .is_none_or(|id| *id == question.id)
        })
        .collect();
    if filters.question.is_some() && in_scope.is_empty() {
        return (Vec::new(), false);
    }
    let mut order: Vec<&Range<usize>> = responses.groups.iter().collect();
    order.sort_unstable_by_key(|group| {
        let latest = responses.latest(group);
        std::cmp::Reverse((latest.at, latest.uuid))
    });
    let row = |group: &Range<usize>, answers: Vec<Option<Answer>>| {
        let latest = responses.latest(group);
        Response {
            uuid: latest.uuid,
            distinct_id: latest.distinct_id.clone(),
            person: latest.person,
            submitted_at: latest.at,
            iteration: latest.iteration,
            outcome: outcome(&responses.events[group.clone()]),
            answers: answers
                .into_iter()
                .zip(&in_scope)
                .filter_map(|(answer, question)| Some((question.index, answer?)))
                .collect(),
        }
    };
    let end = offset.saturating_add(limit);
    if filters.question.is_none() {
        let page = order
            .iter()
            .skip(offset)
            .take(limit)
            .map(|group| row(group, responses.answers(group, &in_scope)))
            .collect();
        return (page, order.len() > end);
    }
    let mut kept = Vec::new();
    let mut matched = 0;
    for group in order {
        let answers = responses.answers(group, &in_scope);
        let Some(target) = answers.first().cloned().flatten() else {
            continue;
        };
        let number = target.number();
        if target.blank()
            || filters
                .score_gte
                .is_some_and(|gte| number.is_none_or(|n| n < gte))
            || filters
                .score_lte
                .is_some_and(|lte| number.is_none_or(|n| n > lte))
        {
            continue;
        }
        matched += 1;
        if matched > end {
            return (kept, true);
        }
        if matched > offset {
            kept.push(row(group, answers));
        }
    }
    (kept, false)
}

static RELATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?(?P<amount>\d*)(?P<unit>[hdwmqy])(?:Start|End)?$").expect("a valid pattern")
});
static CALENDAR_DAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("a valid pattern"));

/// The largest amount of each relative unit jiff spans, so a larger one is refused before the parser panics on it.
fn spans(unit: &str) -> u64 {
    match unit {
        "h" => 175_307_616,
        "d" => 7_304_484,
        "w" => 1_043_497,
        "m" => 239_976,
        "q" => 79_992,
        _ => 19_998,
    }
}

/// `date_from` or `date_to` as PostHog's survey stats read it, in UTC: an end that names a day ends with it.
pub fn date(text: &str, now_ms: i64, is_end: bool) -> Option<i64> {
    let now = jiff::Timestamp::from_millisecond(now_ms)
        .ok()?
        .to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let (parsed, whole_days) = match RELATIVE.captures(text) {
        Some(relative) => {
            let amount = &relative["amount"];
            if !amount.is_empty()
                && amount
                    .parse::<u64>()
                    .ok()
                    .is_none_or(|n| n > spans(&relative["unit"]))
            {
                return None;
            }
            (
                crate::query::dates::parse(text, &now, !is_end),
                &relative["unit"] != "h",
            )
        }
        // The parser reads a relative date anywhere in the text, which is refused here: never hand it one.
        None if text
            .as_bytes()
            .windows(2)
            .any(|pair| pair[0].is_ascii_digit() && b"hdwmqysHDWMQY".contains(&pair[1])) =>
        {
            return None;
        }
        None => {
            let parsed = crate::query::dates::parse(text, &now, false);
            if parsed.delta.is_some() {
                return None;
            }
            (parsed, CALENDAR_DAY.is_match(text))
        }
    };
    let mut time = parsed.time;
    if is_end && whole_days {
        time = crate::query::dates::day_start(&time)
            .checked_add(jiff::Span::new().days(1))
            .ok()?;
        return Some(time.timestamp().as_millisecond() - 1);
    }
    Some(time.timestamp().as_millisecond())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: Kind, at: i64, who: &str, submission: &str, answers: Value) -> Event {
        Event {
            uuid: uuid::Uuid::from_u128(at as u128),
            kind,
            at,
            distinct_id: who.into(),
            person: None,
            survey: uuid::Uuid::nil(),
            submission: submission.into(),
            completed: None,
            iteration: None,
            answers: Some(answers.to_string()),
        }
    }

    fn none() -> Filters {
        Filters {
            question: None,
            score_gte: None,
            score_lte: None,
        }
    }

    #[test]
    fn stats_count_the_latest_response_of_each_submission() {
        let responses = Responses::new(vec![
            event(Kind::Sent, 4, "a", "s1", json!({"$survey_response_q": "4"})),
            event(Kind::Sent, 5, "a", "s1", json!({"$survey_response_q": "5"})),
            event(
                Kind::Dismissed,
                7,
                "c",
                "s3",
                json!({"$survey_response_q": "1"}),
            ),
        ]);
        let shown = Tally {
            total: 3,
            unique: 3,
            first: Some(1),
            last: Some(3),
        };
        let dismissed = Tally {
            total: 2,
            unique: 2,
            first: Some(6),
            last: Some(8),
        };
        let stats = stats(shown, dismissed, 1, &responses);
        assert_eq!(stats["stats"]["survey sent"]["total_count"], 2);
        assert_eq!(stats["stats"]["survey sent"]["unique_persons"], 2);
        assert_eq!(stats["stats"]["survey dismissed"]["total_count"], 2);
        assert_eq!(
            stats["stats"]["survey dismissed"]["unique_persons"], 1,
            "a dismissed and responded"
        );
        assert_eq!(
            stats["stats"]["survey shown"]["unique_persons_only_seen"],
            0
        );
        assert_eq!(stats["rates"]["response_rate"], 66.67);
    }

    #[test]
    fn rates_round_half_to_even_as_python() {
        assert_eq!(rate(1, 32), 3.12);
        assert_eq!(rate(5, 32), 15.62);
        assert_eq!(rate(2, 64), 3.12);
        assert_eq!(rate(2, 3), 66.67);
        assert_eq!(rate(1, 8), 12.5);
        assert_eq!(rate(0, 0), 0.0);
    }

    #[test]
    fn the_latest_answer_is_taken_before_a_blank_one_is_dropped() {
        let questions = questions(&[
            json!({"id": "q0", "type": "rating", "question": "Rate"}),
            json!({"id": "q1", "type": "open", "question": "Why"}),
            json!({"id": "q2", "type": "link", "question": "Visit"}),
        ]);
        let responses = Responses::new(vec![
            event(
                Kind::Sent,
                1,
                "a",
                "s",
                json!({"$survey_response": 3, "$survey_response_q1": "first", "$survey_response_q2": "link clicked"}),
            ),
            event(
                Kind::Sent,
                2,
                "a",
                "s",
                json!({"$survey_response_q0": 5, "$survey_response_q1": "   ", "$survey_response_2": true}),
            ),
        ]);
        let (rows, more) = super::responses(&questions, &responses, &none(), 0, 10);
        assert!(!more);
        assert_eq!(
            rows[0].answers,
            vec![
                (0, Answer::Text("5".into())),
                (1, Answer::Text("   ".into())),
                (2, Answer::Text("link clicked".into()))
            ],
            "rows keep a whitespace answer, as PostHog's"
        );
        let stats = per_question(&questions, &responses);
        assert_eq!(stats[0]["distribution"], json!({"5": 1}));
        assert_eq!(stats[0]["average"], 5.0);
        assert_eq!(
            stats[1]["response_count"], 0,
            "the latest answer is blank, so the older one doesn't count"
        );
        assert_eq!(stats[2]["question_type"], "link");
        assert_eq!(stats[2]["distribution"], json!({"link clicked": 1}));
        let filtered = Filters {
            question: Some("q1".into()),
            ..none()
        };
        assert!(
            super::responses(&questions, &responses, &filtered, 0, 10)
                .0
                .is_empty()
        );
    }

    #[test]
    fn a_distribution_keeps_the_two_hundred_most_frequent_values() {
        let questions = questions(&[
            json!({"id": "q0", "type": "single_choice", "question": "Which", "choices": ["z"]}),
        ]);
        let answers = |values: usize| -> Responses {
            Responses::new(
                (0..values)
                    .map(|n| {
                        let answer = format!("free {n:03}");
                        event(
                            Kind::Sent,
                            n as i64,
                            "a",
                            &format!("s{n}"),
                            json!({"$survey_response_q0": answer}),
                        )
                    })
                    .chain([event(
                        Kind::Sent,
                        999,
                        "b",
                        "chosen",
                        json!({"$survey_response_q0": "z"}),
                    )])
                    .collect(),
            )
        };
        let kept = per_question(&questions, &answers(MAX_DISTRIBUTION - 1));
        assert_eq!(kept[0]["distribution"], json!({"z": 1, "<other>": 199}));
        let cut = per_question(&questions, &answers(MAX_DISTRIBUTION));
        assert_eq!(
            cut[0]["distribution"],
            json!({"<other>": 200}),
            "as PostHog's LIMIT 200 on the answers before they are matched to choices"
        );
        assert_eq!(
            cut[0]["response_count"], 200,
            "the kept groups, as PostHog sums them"
        );
    }

    #[test]
    fn archived_submissions_go_by_their_latest_response() {
        let mut responses = Responses::new(vec![
            event(Kind::Sent, 1, "a", "s1", json!({})),
            event(Kind::Sent, 2, "a", "s1", json!({})),
            event(Kind::Sent, 3, "b", "s2", json!({})),
        ]);
        let archived = HashSet::from([uuid::Uuid::from_u128(1), uuid::Uuid::from_u128(3)]);
        responses.without(&archived);
        let kept: Vec<uuid::Uuid> = responses
            .groups
            .iter()
            .map(|group| responses.latest(group).uuid)
            .collect();
        assert_eq!(kept, [uuid::Uuid::from_u128(2)]);
    }

    #[test]
    fn a_page_parses_only_its_rows() {
        let questions = questions(&[json!({"id": "q0", "type": "open", "question": "Why"})]);
        let mut events: Vec<Event> = (0..5)
            .map(|n| {
                event(
                    Kind::Sent,
                    n,
                    "a",
                    &format!("s{n}"),
                    json!({"$survey_response": "ok"}),
                )
            })
            .collect();
        events[0].answers = Some("not json".into());
        let responses = Responses::new(events);
        let (rows, more) = super::responses(&questions, &responses, &none(), 1, 2);
        assert!(more);
        assert_eq!(
            rows.iter().map(|row| row.submitted_at).collect::<Vec<_>>(),
            [3, 2]
        );
        let (rows, more) = super::responses(&questions, &responses, &none(), 3, 2);
        assert!(!more);
        assert_eq!(
            rows[1].answers,
            [],
            "a row whose answers don't parse answers nothing"
        );
    }

    #[test]
    fn dates_follow_posthog() {
        let now = 1_764_669_600_000; // 2025-12-02T10:00:00Z
        assert_eq!(date("2025-12-01", now, true), Some(1_764_633_599_999));
        assert_eq!(date("2025-12-01", now, false), Some(1_764_547_200_000));
        assert_eq!(date("-24h", now, false), Some(now - 86_400_000));
        assert_eq!(date("-1d", now, false), Some(1_764_547_200_000));
        assert_eq!(date("yesterday-ish", now, false), None);
    }

    #[test]
    fn relative_dates_past_jiffs_span_are_refused_not_panicked_on() {
        let now = 1_764_669_600_000;
        for (unit, largest) in [
            ("h", 175_307_616_u64),
            ("d", 7_304_484),
            ("w", 1_043_497),
            ("m", 239_976),
            ("q", 79_992),
            ("y", 19_998),
        ] {
            assert_eq!(
                date(&format!("-{}{unit}", largest + 1), now, false),
                None,
                "{unit}"
            );
            assert_eq!(
                date(&format!("-{}{unit}", largest + 1), now, true),
                None,
                "{unit}"
            );
            let _ = date(&format!("-{largest}{unit}"), now, false);
        }
        assert_eq!(date("-99999999999999999999999d", now, false), None);
    }
}
