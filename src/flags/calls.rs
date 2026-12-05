//! The `flag_calls` rollup (docs/compat/flags.md §5): the writer counts each `$feature_flag_called` event it
//! stores by flag key, UTC day and response, in the transaction that stores the event, so every count is exact.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashMap, HashSet};

use serde::Deserialize;
use serde_json::value::RawValue;
use toasty::stmt::{Type, Value as Cell};
use uuid::Uuid;

/// The event the rollup counts; the writer compares every stored event's name with it, and does nothing more for
/// any other event.
pub const CALLED: &str = "$feature_flag_called";
/// Distinct responses one flag key keeps a day; the rest are counted under [`OTHER`].
pub const MAX_RESPONSES_PER_DAY: usize = 64;
/// The response the responses past [`MAX_RESPONSES_PER_DAY`] are counted under.
pub const OTHER: &str = "$other";
/// Characters of a flag key, as a flag's key is bounded; a longer `$feature_flag` is not counted.
pub const MAX_KEY_CHARS: usize = 400;
/// Characters of a response; a longer one is counted under [`OTHER`].
pub const MAX_RESPONSE_CHARS: usize = 400;

const DAY_MS: i64 = 86_400_000;
const ROWS_PER_STATEMENT: usize = 200;

/// The UTC day of `timestamp_ms`, in days since the Unix epoch.
pub fn day(timestamp_ms: i64) -> i64 {
    timestamp_ms.div_euclid(DAY_MS)
}

#[derive(Deserialize)]
struct Called<'a> {
    #[serde(rename = "$feature_flag", borrow, default)]
    key: Option<Cow<'a, str>>,
    #[serde(rename = "$feature_flag_response", borrow, default)]
    response: Option<&'a RawValue>,
}

/// `$feature_flag_response` as the rollup files it: a string as it is, any other JSON as its text, `null` when
/// missing.
fn response_text(response: Option<&RawValue>) -> String {
    let Some(raw) = response else {
        return "null".to_owned();
    };
    let text = match serde_json::from_str::<Cow<'_, str>>(raw.get()) {
        Ok(text) => text.into_owned(),
        Err(_) => raw.get().trim().to_owned(),
    };
    if text.chars().count() > MAX_RESPONSE_CHARS {
        OTHER.to_owned()
    } else {
        text
    }
}

/// The calls one writer transaction stores: counts by project, key, day and response, and each key's latest time.
#[derive(Default)]
pub struct Calls {
    counts: BTreeMap<(Uuid, String, i64), BTreeMap<String, i64>>,
    last: HashMap<(Uuid, String), i64>,
}

impl Calls {
    /// Counts a stored [`CALLED`] event; one without a usable `$feature_flag` is not counted. Returns the bytes
    /// it added.
    pub fn add(&mut self, project: Uuid, timestamp_ms: i64, properties: &str) -> usize {
        let Ok(called) = serde_json::from_str::<Called<'_>>(properties) else {
            return 0;
        };
        let Some(key) = called.key.filter(|key| !key.is_empty()) else {
            return 0;
        };
        if key.chars().count() > MAX_KEY_CHARS {
            return 0;
        }
        let response = response_text(called.response);
        let bytes = key.len() + response.len();
        let key = key.into_owned();
        *self
            .counts
            .entry((project, key.clone(), day(timestamp_ms)))
            .or_default()
            .entry(response)
            .or_default() += 1;
        let last = self.last.entry((project, key)).or_insert(timestamp_ms);
        *last = (*last).max(timestamp_ms);
        bytes
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// Events counted.
    pub fn len(&self) -> i64 {
        self.counts.values().flat_map(BTreeMap::values).sum()
    }
}

/// The responses `flag_calls` holds for one key and day.
async fn stored_responses(
    db: &mut dyn toasty::Executor,
    project: Uuid,
    key: &str,
    day: i64,
) -> toasty::Result<HashSet<String>> {
    let rows = toasty::sql::query(
        "SELECT response FROM flag_calls WHERE project_id = ?1 AND flag_key = ?2 AND day = ?3",
    )
    .bind(project.as_bytes().to_vec())
    .bind(key.to_owned())
    .bind(day)
    .column_types([Type::String])
    .exec(db)
    .await?;
    Ok(rows
        .into_iter()
        .filter_map(|row| match row {
            Cell::Record(record) => match record.fields.into_iter().next() {
                Some(Cell::String(response)) => Some(response),
                _ => None,
            },
            _ => None,
        })
        .collect())
}

/// Adds `calls` to `flag_calls` and `flag_last_calls`; a key keeps [`MAX_RESPONSES_PER_DAY`] responses a day.
pub async fn store(db: &mut dyn toasty::Executor, calls: &Calls) -> toasty::Result<()> {
    let mut rows: Vec<(Uuid, &str, i64, String, i64)> = Vec::new();
    for ((project, key, day), responses) in &calls.counts {
        let mut kept = stored_responses(db, *project, key, *day).await?;
        let mut folded: BTreeMap<String, i64> = BTreeMap::new();
        for (response, count) in responses {
            let filed = if kept.contains(response) || kept.len() < MAX_RESPONSES_PER_DAY {
                kept.insert(response.clone());
                response.clone()
            } else {
                OTHER.to_owned()
            };
            *folded.entry(filed).or_default() += count;
        }
        rows.extend(
            folded
                .into_iter()
                .map(|(response, count)| (*project, key.as_str(), *day, response, count)),
        );
    }
    for chunk in rows.chunks(ROWS_PER_STATEMENT) {
        let values: Vec<String> = (0..chunk.len())
            .map(|row| {
                let at = row * 5;
                format!(
                    "(?{}, ?{}, ?{}, ?{}, ?{})",
                    at + 1,
                    at + 2,
                    at + 3,
                    at + 4,
                    at + 5
                )
            })
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO flag_calls (project_id, flag_key, day, response, count) VALUES {} \
             ON CONFLICT (project_id, flag_key, day, response) DO UPDATE SET count = flag_calls.count + excluded.count",
            values.join(", ")
        ));
        for (project, key, day, response, count) in chunk {
            statement = statement
                .bind(project.as_bytes().to_vec())
                .bind((*key).to_owned())
                .bind(*day)
                .bind(response.clone())
                .bind(*count);
        }
        statement.exec(db).await?;
    }
    let last: Vec<(&(Uuid, String), &i64)> = calls.last.iter().collect();
    for chunk in last.chunks(ROWS_PER_STATEMENT) {
        let values: Vec<String> = (0..chunk.len())
            .map(|row| format!("(?{}, ?{}, ?{})", row * 3 + 1, row * 3 + 2, row * 3 + 3))
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO flag_last_calls (project_id, flag_key, last_at_ms) VALUES {} \
             ON CONFLICT (project_id, flag_key) DO UPDATE \
             SET last_at_ms = MAX(flag_last_calls.last_at_ms, excluded.last_at_ms)",
            values.join(", ")
        ));
        for ((project, key), at) in chunk {
            statement = statement
                .bind(project.as_bytes().to_vec())
                .bind(key.clone())
                .bind(**at);
        }
        statement.exec(db).await?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_response_is_filed_as_its_text_and_a_missing_one_as_null() {
        let mut calls = Calls::default();
        let project = Uuid::nil();
        for properties in [
            r#"{"$feature_flag": "a", "$feature_flag_response": "control"}"#,
            r#"{"$feature_flag": "a", "$feature_flag_response": true}"#,
            r#"{"$feature_flag": "a", "$feature_flag_response": "true"}"#,
            r#"{"$feature_flag": "a", "$feature_flag_response": null}"#,
            r#"{"$feature_flag": "a"}"#,
            r#"{"$feature_flag": "a", "$feature_flag_response": 3}"#,
            r#"{"$feature_flag": "", "$feature_flag_response": true}"#,
            r#"{"$feature_flag_response": true}"#,
            r#"{"$feature_flag": 7}"#,
            "not json",
        ] {
            calls.add(project, 86_400_000 + 5, properties);
        }
        let counted: Vec<(&str, i64)> = calls.counts[&(project, "a".to_owned(), 1)]
            .iter()
            .map(|(response, count)| (response.as_str(), *count))
            .collect();
        assert_eq!(
            counted,
            [("3", 1), ("control", 1), ("null", 2), ("true", 2)]
        );
        assert_eq!(calls.len(), 6);
    }

    #[test]
    fn days_are_utc_and_keys_and_responses_are_bounded() {
        assert_eq!((day(-1), day(0), day(86_399_999)), (-1, 0, 0));
        let mut calls = Calls::default();
        let project = Uuid::nil();
        let key = |length: usize| "k".repeat(length);
        let body = |key: &str, response: &str| {
            serde_json::json!({"$feature_flag": key, "$feature_flag_response": response})
                .to_string()
        };
        assert!(calls.add(project, 0, &body(&key(400), "on")) > 0);
        assert_eq!(calls.add(project, 0, &body(&key(401), "on")), 0);
        calls.add(project, 0, &body("r", &"v".repeat(400)));
        calls.add(project, 0, &body("r", &"v".repeat(401)));
        let responses: Vec<usize> = calls.counts[&(project, "r".to_owned(), 0)]
            .keys()
            .map(String::len)
            .collect();
        assert_eq!(responses, [OTHER.len(), 400]);
    }
}
