//! Adapted from PostHog's survey results (`products/surveys/backend/responses/{stats,fetch_rows,per_question_stats}.py`,
//! MIT), see THIRD_PARTY_NOTICES.md. They fold in Rust the `survey_events` rows one index range reads.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use crate::api::rows::{Binds, Row, iso};

/// Survey events one results request reads; past it, the request asks for a shorter range.
pub const MAX_RESULT_EVENTS: usize = 100_000;
/// Values one question's distribution lists, the most frequent first, as PostHog's.
const MAX_DISTRIBUTION: usize = 200;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Shown,
    Sent,
    Dismissed,
    Abandoned,
}

impl Kind {
    fn read(text: &str) -> Option<Self> {
        Some(match text {
            "shown" => Self::Shown,
            "sent" => Self::Sent,
            "dismissed" => Self::Dismissed,
            "abandoned" => Self::Abandoned,
            _ => return None,
        })
    }
}

/// One `survey_events` row as results read it.
#[derive(Debug, Clone)]
pub struct Event {
    pub uuid: uuid::Uuid,
    pub kind: Kind,
    pub at: i64,
    pub distinct_id: String,
    /// The distinct id's person now, when it has one.
    pub person: Option<uuid::Uuid>,
    pub survey: uuid::Uuid,
    pub submission: String,
    pub completed: Option<bool>,
    pub partial: bool,
    pub iteration: Option<i64>,
    pub answers: Map<String, Value>,
}

impl Event {
    /// A `survey sent`, or a dismissal or abandonment with an answer: PostHog's response events.
    pub fn is_response(&self) -> bool {
        self.kind == Kind::Sent
            || matches!(self.kind, Kind::Dismissed | Kind::Abandoned) && self.partial
    }

    fn who(&self) -> String {
        self.person.map_or_else(
            || format!("d:{}", self.distinct_id),
            |person| person.to_string(),
        )
    }
}

/// Which rows to read.
pub struct Reading {
    /// One survey, or every survey of the project not archived.
    pub survey: Option<uuid::Uuid>,
    pub from_ms: i64,
    pub to_ms: i64,
    /// Shown and plain dismissals too, not only response events.
    pub all_kinds: bool,
    /// Each row's person, for unique counts.
    pub persons: bool,
    pub answers: bool,
}

pub enum ReadError {
    /// More than [`MAX_RESULT_EVENTS`].
    TooMany,
    Database(toasty::Error),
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
    Type::Bool,
    Type::I64,
    Type::String,
];

impl Reading {
    /// The statement and its values: one index range per kind, as `UNION ALL` branches.
    pub fn statement(&self, project: uuid::Uuid) -> (String, Binds) {
        let mut binds = Binds::new(project);
        let survey = self.survey.map(|survey| binds.uuid(survey));
        let from = binds.int(self.from_ms);
        let to = binds.int(self.to_ms);
        let limit = binds.int(MAX_RESULT_EVENTS as i64 + 1);
        let person = if self.persons { "d.person_id" } else { "NULL" };
        let answers = if self.answers { "e.answers" } else { "NULL" };
        let persons = if self.persons {
            " LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id"
        } else {
            ""
        };
        let kinds: &[(&str, bool)] = if self.all_kinds {
            &[
                ("shown", false),
                ("sent", false),
                ("dismissed", false),
                ("abandoned", true),
            ]
        } else {
            &[("sent", false), ("dismissed", true), ("abandoned", true)]
        };
        let branches: Vec<String> = kinds
            .iter()
            .map(|(kind, partial)| {
                let partial = if *partial { " AND e.partially_completed" } else { "" };
                let select = format!(
                    "SELECT e.uuid, e.kind, e.timestamp_ms, e.distinct_id, {person}, e.survey_id, e.submission, \
                     e.completed, e.partially_completed, e.iteration, {answers}"
                );
                match &survey {
                    Some(survey) => format!(
                        "{select} FROM survey_events e INDEXED BY index_survey_events_by_project_id_and_survey_id_and_kind_and_timestamp_ms{persons} WHERE e.project_id = ?1 AND e.survey_id = {survey} \
                         AND e.kind = '{kind}' AND e.timestamp_ms >= {from} AND e.timestamp_ms <= {to}{partial}"
                    ),
                    None => format!(
                        "{select} FROM surveys s JOIN survey_events e INDEXED BY index_survey_events_by_project_id_and_survey_id_and_kind_and_timestamp_ms ON e.project_id = s.project_id \
                         AND e.survey_id = s.id AND e.kind = '{kind}' AND e.timestamp_ms >= {from} \
                         AND e.timestamp_ms <= {to}{persons} WHERE s.project_id = ?1 AND NOT s.archived{partial}"
                    ),
                }
            })
            .collect();
        (
            format!("{} LIMIT {limit}", branches.join(" UNION ALL ")),
            binds,
        )
    }

    pub async fn read(
        &self,
        db: &toasty::Db,
        project: uuid::Uuid,
    ) -> Result<Vec<Event>, ReadError> {
        let (sql, binds) = self.statement(project);
        let rows = binds
            .query(db, &sql, COLUMNS)
            .await
            .map_err(ReadError::Database)?;
        if rows.len() > MAX_RESULT_EVENTS {
            return Err(ReadError::TooMany);
        }
        Ok(rows.iter().filter_map(event).collect())
    }
}

fn event(row: &Row) -> Option<Event> {
    Some(Event {
        uuid: row.uuid(0),
        kind: Kind::read(&row.text(1))?,
        at: row.int(2),
        distinct_id: row.text(3),
        person: row.optional_uuid(4),
        survey: row.uuid(5),
        submission: row.text(6),
        completed: row.optional_flag(7),
        partial: row.flag(8),
        iteration: row.optional_int(9),
        answers: row.object(10),
    })
}

/// Counts of one event name, as PostHog's `EventStats`.
#[derive(Default)]
struct Counts {
    total: i64,
    persons: HashSet<String>,
    first: Option<i64>,
    last: Option<i64>,
}

impl Counts {
    fn add(&mut self, event: &Event) {
        self.total += 1;
        self.persons.insert(event.who());
        self.first = Some(self.first.map_or(event.at, |first| first.min(event.at)));
        self.last = Some(self.last.map_or(event.at, |last| last.max(event.at)));
    }
}

/// Response events, the latest of each submission of each survey only.
fn latest_responses(events: &[Event]) -> HashSet<uuid::Uuid> {
    let mut latest: HashMap<(uuid::Uuid, &str), &Event> = HashMap::new();
    for event in events.iter().filter(|event| event.is_response()) {
        latest
            .entry((event.survey, event.submission.as_str()))
            .and_modify(|kept| {
                if (event.at, event.uuid) > (kept.at, kept.uuid) {
                    *kept = event;
                }
            })
            .or_insert(event);
    }
    latest.values().map(|event| event.uuid).collect()
}

/// `{stats, rates}` of `get_survey_stats`.
pub fn stats(events: &[Event]) -> Value {
    let latest = latest_responses(events);
    let (mut shown, mut dismissed, mut sent) =
        (Counts::default(), Counts::default(), Counts::default());
    let (mut plain_dismissers, mut responders) = (HashSet::new(), HashSet::new());
    for event in events {
        if event.is_response() {
            responders.insert(event.who());
            if latest.contains(&event.uuid) {
                sent.add(event);
            }
        } else if event.kind == Kind::Shown {
            shown.add(event);
        } else if event.kind == Kind::Dismissed {
            plain_dismissers.insert(event.who());
            dismissed.add(event);
        }
    }
    let both = plain_dismissers.intersection(&responders).count() as i64;
    let unique = |counts: &Counts| counts.persons.len() as i64;
    let dismissed_unique = (unique(&dismissed) - both).max(0);
    let entry = |counts: &Counts, unique: i64, only: (i64, i64)| {
        json!({
            "total_count": counts.total,
            "total_count_only_seen": only.0,
            "unique_persons": unique,
            "unique_persons_only_seen": only.1,
            "first_seen": counts.first.map(iso),
            "last_seen": counts.last.map(iso),
        })
    };
    let only_seen = (
        (shown.total - dismissed.total - sent.total).max(0),
        (unique(&shown) - dismissed_unique - unique(&sent)).max(0),
    );
    let rate = |part: i64, whole: i64| {
        if whole == 0 {
            0.0
        } else {
            (part as f64 / whole as f64 * 10_000.0).round() / 100.0
        }
    };
    let rates = if shown.total > 0 {
        json!({
            "response_rate": rate(sent.total, shown.total),
            "dismissal_rate": rate(dismissed.total, shown.total),
            "unique_users_response_rate": rate(unique(&sent), unique(&shown)),
            "unique_users_dismissal_rate": rate(dismissed_unique, unique(&shown)),
        })
    } else {
        zero_rates()
    };
    json!({
        "stats": {
            "survey shown": entry(&shown, unique(&shown), only_seen),
            "survey dismissed": entry(&dismissed, dismissed_unique, (0, 0)),
            "survey sent": entry(&sent, unique(&sent), (0, 0)),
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

/// `resolve_question_metadata` with `build_choice_translation_map`: the questions that take an answer, not links.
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
            if kind == "link" {
                return None;
            }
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
    fn read(value: &Value) -> Option<Self> {
        let text = |value: &Value| match value {
            Value::String(text) => Some(text.clone()),
            Value::Number(number) => Some(number.to_string()),
            Value::Bool(flag) => Some(flag.to_string()),
            _ => None,
        };
        match value {
            Value::Array(items) => {
                let items: Vec<String> = items.iter().filter_map(text).collect();
                (!items.is_empty()).then_some(Self::List(items))
            }
            value => text(value)
                .filter(|text| !text.trim().is_empty())
                .map(Self::Text),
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

/// The answer `event` gives `question`: `$survey_response_<id>` first, then the index key.
fn answer(question: &Question, event: &Event) -> Option<Answer> {
    let by_id = (!question.id.is_empty())
        .then(|| {
            event
                .answers
                .get(&format!("$survey_response_{}", question.id))
        })
        .flatten()
        .and_then(Answer::read);
    by_id.or_else(|| {
        let key = match question.index {
            0 => "$survey_response".to_owned(),
            index => format!("$survey_response_{index}"),
        };
        event.answers.get(&key).and_then(Answer::read)
    })
}

/// One submission: its response events, oldest first.
pub struct Submission<'a> {
    pub events: Vec<&'a Event>,
}

impl Submission<'_> {
    fn latest(&self) -> &Event {
        self.events.last().expect("a submission has an event")
    }

    /// The latest non-empty answer across the submission's events.
    fn answer(&self, question: &Question) -> Option<Answer> {
        self.events
            .iter()
            .rev()
            .find_map(|event| answer(question, event))
    }

    /// `completed` when a `survey sent` didn't say it was incomplete, else how its latest event ended it.
    fn outcome(&self) -> &'static str {
        if self
            .events
            .iter()
            .any(|event| event.kind == Kind::Sent && event.completed != Some(false))
        {
            "completed"
        } else if self.latest().kind == Kind::Dismissed {
            "dismissed"
        } else {
            "abandoned"
        }
    }
}

/// Response events grouped by survey and submission, each group oldest first.
pub fn submissions(events: &[Event]) -> Vec<Submission<'_>> {
    let mut groups: HashMap<(uuid::Uuid, &str), Vec<&Event>> = HashMap::new();
    for event in events.iter().filter(|event| event.is_response()) {
        groups
            .entry((event.survey, event.submission.as_str()))
            .or_default()
            .push(event);
    }
    groups
        .into_values()
        .map(|mut events| {
            events.sort_by_key(|event| (event.at, event.uuid));
            Submission { events }
        })
        .collect()
}

/// `fetch_per_question_stats`, with a multiple choice counted per selected choice.
pub fn per_question(questions: &[Question], events: &[Event]) -> Vec<Value> {
    let submissions = submissions(events);
    questions
        .iter()
        .map(|question| {
            let answers: Vec<Answer> = submissions
                .iter()
                .filter_map(|submission| submission.answer(question))
                .collect();
            let mut result = json!({
                "question_id": question.id,
                "question_index": question.index,
                "question_text": question.text,
                "question_type": question.kind,
                "response_count": answers.len(),
                "distribution": {},
                "average": null,
            });
            if question.kind == "open" {
                return result;
            }
            let mut counts: BTreeMap<String, i64> = BTreeMap::new();
            for answer in &answers {
                match answer {
                    Answer::Text(text) => *counts.entry(text.clone()).or_default() += 1,
                    Answer::List(items) => {
                        for item in items.iter().collect::<HashSet<_>>() {
                            *counts.entry(item.clone()).or_default() += 1;
                        }
                    }
                }
            }
            let mut ranked: Vec<(String, i64)> = counts.into_iter().collect();
            ranked.sort_by(|a, b| b.1.cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
            ranked.truncate(MAX_DISTRIBUTION);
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
    pub submitted_at: i64,
    pub iteration: Option<i64>,
    pub outcome: &'static str,
    pub answers: Vec<(usize, Answer)>,
}

/// `fetch_response_rows`: one row per submission, newest first; and whether more follow the page.
pub fn responses(
    questions: &[Question],
    events: &[Event],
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
    let mut rows: Vec<Response> = submissions(events)
        .iter()
        .filter_map(|submission| {
            let answers: Vec<(usize, Answer)> = in_scope
                .iter()
                .enumerate()
                .filter_map(|(at, question)| submission.answer(question).map(|answer| (at, answer)))
                .collect();
            if filters.question.is_some() {
                let target = answers.first()?;
                let number = target.1.number();
                if filters
                    .score_gte
                    .is_some_and(|gte| number.is_none_or(|n| n < gte))
                    || filters
                        .score_lte
                        .is_some_and(|lte| number.is_none_or(|n| n > lte))
                {
                    return None;
                }
            }
            let latest = submission.latest();
            Some(Response {
                uuid: latest.uuid,
                distinct_id: latest.distinct_id.clone(),
                submitted_at: latest.at,
                iteration: latest.iteration,
                outcome: submission.outcome(),
                answers: answers
                    .into_iter()
                    .map(|(at, answer)| (in_scope[at].index, answer))
                    .collect(),
            })
        })
        .collect();
    rows.sort_by_key(|row| std::cmp::Reverse((row.submitted_at, row.uuid)));
    let has_more = rows.len() > offset.saturating_add(limit);
    (
        rows.into_iter().skip(offset).take(limit).collect(),
        has_more,
    )
}

static RELATIVE: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^-?\d*(?P<unit>[hdwmqy])(?:Start|End)?$").expect("a valid pattern")
});
static CALENDAR_DAY: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^\d{4}-\d{2}-\d{2}$").expect("a valid pattern"));

/// `date_from` or `date_to` as PostHog's survey stats read it, in UTC: an end that names a day ends with it.
pub fn date(text: &str, now_ms: i64, is_end: bool) -> Option<i64> {
    let now = jiff::Timestamp::from_millisecond(now_ms)
        .ok()?
        .to_zoned_datetime(jiff::tz::TimeZone::UTC);
    let (parsed, whole_days) = match RELATIVE.captures(text) {
        Some(relative) => (
            crate::query::dates::parse(text, &now, !is_end),
            &relative["unit"] != "h",
        ),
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
            partial: answers
                .as_object()
                .is_some_and(|answers| !answers.is_empty()),
            iteration: None,
            answers: answers.as_object().cloned().unwrap_or_default(),
        }
    }

    #[test]
    fn stats_count_the_latest_response_of_each_submission() {
        let events = vec![
            event(Kind::Shown, 1, "a", "1", json!({})),
            event(Kind::Shown, 2, "b", "2", json!({})),
            event(Kind::Shown, 3, "c", "3", json!({})),
            event(Kind::Sent, 4, "a", "s1", json!({"$survey_response_q": "4"})),
            event(Kind::Sent, 5, "a", "s1", json!({"$survey_response_q": "5"})),
            event(Kind::Dismissed, 6, "b", "s2", json!({})),
            event(
                Kind::Dismissed,
                7,
                "c",
                "s3",
                json!({"$survey_response_q": "1"}),
            ),
            event(Kind::Dismissed, 8, "a", "s4", json!({})),
        ];
        let stats = stats(&events);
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
    fn answers_merge_latest_non_empty_with_index_fallback() {
        let questions = questions(&[
            json!({"id": "q0", "type": "rating", "question": "Rate"}),
            json!({"id": "q1", "type": "open", "question": "Why"}),
        ]);
        let events = vec![
            event(
                Kind::Sent,
                1,
                "a",
                "s",
                json!({"$survey_response": 3, "$survey_response_q1": "first"}),
            ),
            event(
                Kind::Sent,
                2,
                "a",
                "s",
                json!({"$survey_response_q0": 5, "$survey_response_q1": ""}),
            ),
        ];
        let filters = Filters {
            question: None,
            score_gte: None,
            score_lte: None,
        };
        let (rows, more) = responses(&questions, &events, &filters, 0, 10);
        assert!(!more);
        assert_eq!(
            rows[0].answers,
            vec![
                (0, Answer::Text("5".into())),
                (1, Answer::Text("first".into()))
            ]
        );
        let stats = per_question(&questions, &events);
        assert_eq!(stats[0]["distribution"], json!({"5": 1}));
        assert_eq!(stats[0]["average"], 5.0);
        assert_eq!(stats[1]["response_count"], 1);
    }

    #[test]
    fn a_distribution_keeps_the_two_hundred_most_frequent_values() {
        let questions = questions(&[
            json!({"id": "q0", "type": "single_choice", "question": "Which", "choices": ["z"]}),
        ]);
        let answers = |values: usize| -> Vec<Event> {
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
                .collect()
        };
        let kept = per_question(&questions, &answers(MAX_DISTRIBUTION - 1));
        assert_eq!(kept[0]["distribution"], json!({"z": 1, "<other>": 199}));
        let cut = per_question(&questions, &answers(MAX_DISTRIBUTION));
        assert_eq!(
            cut[0]["distribution"],
            json!({"<other>": 200}),
            "as PostHog's LIMIT 200 on the answers before they are matched to choices"
        );
        assert_eq!(cut[0]["response_count"], 201);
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
}
