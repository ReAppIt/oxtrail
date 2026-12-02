//! Adapted from PostHog's `rust/property-defs-rs` (MIT), see THIRD_PARTY_NOTICES.md. Event and
//! property definitions, kept by the writer as events are stored: what each event records and
//! how a property's type is decided are PostHog's (docs/compat/definitions.md).

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::LazyLock;

use serde_json::value::RawValue;
use toasty::stmt::{Type, Value};

use crate::models::Backfill;

/// PostHog's `type` of a property definition: an event's property…
pub const EVENT_PROPERTY: i64 = 1;
/// …or a person's.
pub const PERSON_PROPERTY: i64 = 2;
/// …or a group's, with its group type's index.
pub const GROUP_PROPERTY: i64 = 3;
/// A group property's kind in [`Sightings`] and its id is this plus its group type's index.
const GROUP_KINDS: i64 = 10;

const NAMESPACE: uuid::Uuid = uuid::uuid!("6f1b2c3d-1e9a-4f0b-9a57-0d7c1a4b8e21");

/// The id of a project's event definition.
pub fn event_id(project: uuid::Uuid, name: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(&NAMESPACE, format!("{project}:event:{name}").as_bytes())
}

/// The id of a project's property definition of `kind`.
pub fn property_id(project: uuid::Uuid, kind: i64, name: &str) -> uuid::Uuid {
    uuid::Uuid::new_v5(
        &NAMESPACE,
        format!("{project}:property:{kind}:{name}").as_bytes(),
    )
}

/// Events PostHog makes for itself, which get no definitions.
const SKIP_EVENTS: [&str; 1] = ["$$plugin_metrics"];
/// Event properties with a meaning of their own, which aren't defined.
const SKIP_PROPERTIES: [&str; 9] = [
    "$set",
    "$set_once",
    "$unset",
    "$group_0",
    "$group_1",
    "$group_2",
    "$group_3",
    "$group_4",
    "$groups",
];
/// Event properties defined but not tied to the events they're on: flags are global.
const UNSCOPED_PREFIXES: [&str; 2] = ["$feature/", "$feature_enrollment/"];
/// Person properties named per device, which would each be a definition.
const SKIP_PERSON_PREFIXES: [&str; 1] = ["$device_push_subscription_"];
/// The longest event or property name with a definition, in bytes.
const MAX_NAME: usize = 200;
/// An event that would make more updates than this makes none.
const MAX_UPDATES: usize = 10_000;
/// Entries [`Known`] keeps of each kind; past that it starts over.
const MAX_KNOWN: usize = 100_000;
/// An event definition's `last_seen_at` is written at most once per name in this period.
const LAST_SEEN_PERIOD_MS: i64 = 3_600_000;
const SIX_MONTHS_SECS: i64 = 15_768_000;

/// What stored events add to the definitions.
#[derive(Default)]
pub struct Sightings {
    /// Each event name's first and last arrival, in Unix milliseconds.
    events: HashMap<(uuid::Uuid, String), (i64, i64)>,
    /// Each property's type, when a value told it.
    properties: HashMap<(uuid::Uuid, i64, String), Option<&'static str>>,
    /// The properties each event name carries.
    pairs: HashSet<(uuid::Uuid, String, String)>,
}

/// A JSON object's members, their values left unparsed.
type Members<'a> = BTreeMap<String, &'a RawValue>;

impl Sightings {
    pub fn is_empty(&self) -> bool {
        self.events.is_empty() && self.properties.is_empty() && self.pairs.is_empty()
    }

    /// Adds a stored event: `properties` is its JSON object, `at_ms` when it arrived.
    pub fn add(&mut self, project: uuid::Uuid, event: &str, properties: &str, at_ms: i64) {
        if SKIP_EVENTS.contains(&event) || event.len() > MAX_NAME {
            return;
        }
        let members: Members = serde_json::from_str(properties).unwrap_or_default();
        let person: Vec<Members> = if event == "$groupidentify" {
            Vec::new()
        } else {
            ["$set", "$set_once"]
                .iter()
                .filter_map(|key| members.get(*key))
                .filter_map(|raw| serde_json::from_str(raw.get()).ok())
                .collect()
        };
        let updates = 1 + 2 * members.len() + person.iter().map(BTreeMap::len).sum::<usize>();
        if updates > MAX_UPDATES {
            tracing::warn!(
                event,
                updates,
                "an event with too many properties gets no definitions"
            );
            return;
        }
        let seen = self
            .events
            .entry((project, event.to_owned()))
            .or_insert((at_ms, at_ms));
        *seen = (seen.0.min(at_ms), seen.1.max(at_ms));
        // `$groupidentify` defines group properties instead, in the writer's group step.
        if event == "$groupidentify" {
            return;
        }
        for (key, raw) in &members {
            if SKIP_PROPERTIES.contains(&key.as_str()) || key.len() > MAX_NAME {
                continue;
            }
            if !UNSCOPED_PREFIXES
                .iter()
                .any(|prefix| key.starts_with(prefix))
            {
                self.pairs.insert((project, event.to_owned(), key.clone()));
            }
            self.property(project, EVENT_PROPERTY, key, raw);
        }
        for (key, raw) in person.iter().flatten() {
            if key.len() > MAX_NAME
                || SKIP_PERSON_PREFIXES
                    .iter()
                    .any(|prefix| key.starts_with(prefix))
            {
                continue;
            }
            self.property(project, PERSON_PROPERTY, key, raw);
        }
    }

    /// Adds what `$groupidentify` set on a group of the type at `index`; nothing for an index past 0 to 4, or a set
    /// of more than [`MAX_UPDATES`] properties.
    pub fn group(
        &mut self,
        project: uuid::Uuid,
        index: i64,
        set: &serde_json::Map<String, serde_json::Value>,
    ) {
        if !(0..crate::groups::MAX_GROUP_TYPES).contains(&index) {
            return;
        }
        if set.len() > MAX_UPDATES {
            tracing::warn!(
                updates = set.len(),
                "a group set with too many properties gets no definitions"
            );
            return;
        }
        for (key, value) in set {
            if key.len() <= MAX_NAME {
                self.typed(project, GROUP_KINDS + index, key, group_type(value));
            }
        }
    }

    fn property(&mut self, project: uuid::Uuid, kind: i64, key: &str, raw: &RawValue) {
        let found = detect_type(key, raw);
        self.typed(project, kind, key, found);
    }

    fn typed(&mut self, project: uuid::Uuid, kind: i64, key: &str, found: Option<&'static str>) {
        let known = self
            .properties
            .entry((project, kind, key.to_owned()))
            .or_insert(found);
        if known.is_none() {
            *known = found;
        }
    }
}

/// What the writer has stored lately, so a batch writes only what's new.
#[derive(Default)]
pub struct Known {
    /// The period in which each event definition's `last_seen_at` was last written.
    events: HashMap<(uuid::Uuid, String), i64>,
    /// Whether each property definition was written with a type.
    properties: HashMap<(uuid::Uuid, i64, String), bool>,
    pairs: HashSet<(uuid::Uuid, String, String)>,
}

impl Known {
    /// What of `sightings` isn't stored yet.
    pub fn unknown(&self, sightings: Sightings) -> Sightings {
        let Sightings {
            events,
            properties,
            pairs,
        } = sightings;
        Sightings {
            events: events
                .into_iter()
                .filter(|(key, (_, last))| {
                    self.events
                        .get(key)
                        .is_none_or(|period| *period < last / LAST_SEEN_PERIOD_MS)
                })
                .collect(),
            properties: properties
                .into_iter()
                .filter(|(key, found)| match self.properties.get(key) {
                    None => true,
                    Some(typed) => !typed && found.is_some(),
                })
                .collect(),
            pairs: pairs
                .into_iter()
                .filter(|pair| !self.pairs.contains(pair))
                .collect(),
        }
    }

    /// Notes `stored` as written.
    pub fn remember(&mut self, stored: &Sightings) {
        if self.events.len() + stored.events.len() > MAX_KNOWN {
            self.events.clear();
        }
        if self.properties.len() + stored.properties.len() > MAX_KNOWN {
            self.properties.clear();
        }
        if self.pairs.len() + stored.pairs.len() > MAX_KNOWN {
            self.pairs.clear();
        }
        for (key, (_, last)) in &stored.events {
            self.events.insert(key.clone(), last / LAST_SEEN_PERIOD_MS);
        }
        for (key, found) in &stored.properties {
            let typed = self.properties.entry(key.clone()).or_default();
            *typed |= found.is_some();
        }
        self.pairs.extend(stored.pairs.iter().cloned());
    }
}

/// Rows per `INSERT`.
const ROWS_PER_STATEMENT: usize = 100;

/// Writes `sightings`: new definitions, later `last_seen_at`s, earlier `created_at`s, and types for
/// properties that had none. A type once set stays, as in PostHog.
pub async fn store(
    executor: &mut dyn toasty::Executor,
    sightings: &Sightings,
) -> toasty::Result<()> {
    let events: Vec<_> = sightings.events.iter().collect();
    for chunk in events.chunks(ROWS_PER_STATEMENT) {
        let rows: Vec<String> = (0..chunk.len())
            .map(|row| {
                let at = row * 5;
                format!(
                    "(?{}, ?{}, ?{}, ?{}, ?{}, '[]', 0, 0)",
                    at + 1,
                    at + 2,
                    at + 3,
                    at + 4,
                    at + 5
                )
            })
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO event_definitions \
             (id, project_id, name, created_at_ms, last_seen_at_ms, tags, verified, hidden) \
             VALUES {} ON CONFLICT (id) DO UPDATE SET \
             created_at_ms = CASE WHEN created_at_ms IS NULL OR excluded.created_at_ms < created_at_ms \
               THEN excluded.created_at_ms ELSE created_at_ms END, \
             last_seen_at_ms = CASE WHEN last_seen_at_ms IS NULL OR excluded.last_seen_at_ms > last_seen_at_ms \
               THEN excluded.last_seen_at_ms ELSE last_seen_at_ms END",
            rows.join(", ")
        ));
        for ((project, name), (first, last)) in chunk {
            statement = statement
                .bind(event_id(*project, name).as_bytes().to_vec())
                .bind(project.as_bytes().to_vec())
                .bind(name.clone())
                .bind(*first)
                .bind(*last);
        }
        statement.exec(executor).await?;
    }
    let properties: Vec<_> = sightings.properties.iter().collect();
    for chunk in properties.chunks(ROWS_PER_STATEMENT) {
        let rows: Vec<String> = chunk
            .iter()
            .enumerate()
            .map(|(row, ((_, kind, _), found))| {
                let at = row * 4;
                let property_type = found.map_or("NULL".to_owned(), |name| format!("'{name}'"));
                let index = (*kind >= GROUP_KINDS).then(|| kind - GROUP_KINDS);
                let index = index.map_or("NULL".to_owned(), |index| index.to_string());
                format!(
                    "(?{}, ?{}, ?{}, ?{}, {property_type}, '[]', 0, 0, {index})",
                    at + 1,
                    at + 2,
                    at + 3,
                    at + 4
                )
            })
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO property_definitions \
             (id, project_id, kind, name, property_type, tags, verified, hidden, group_type_index) \
             VALUES {} ON CONFLICT (id) DO UPDATE SET property_type = excluded.property_type \
             WHERE property_type IS NULL AND excluded.property_type IS NOT NULL",
            rows.join(", ")
        ));
        for ((project, kind, name), _) in chunk {
            statement = statement
                .bind(property_id(*project, *kind, name).as_bytes().to_vec())
                .bind(project.as_bytes().to_vec())
                .bind(if *kind >= GROUP_KINDS {
                    GROUP_PROPERTY
                } else {
                    *kind
                })
                .bind(name.clone());
        }
        statement.exec(executor).await?;
    }
    let pairs: Vec<_> = sightings.pairs.iter().collect();
    for chunk in pairs.chunks(ROWS_PER_STATEMENT) {
        let rows: Vec<String> = (0..chunk.len())
            .map(|row| format!("(?{}, ?{}, ?{})", row * 3 + 1, row * 3 + 2, row * 3 + 3))
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO event_properties (project_id, event, property) VALUES {} \
             ON CONFLICT DO NOTHING",
            rows.join(", ")
        ));
        for (project, event, property) in chunk {
            statement = statement
                .bind(project.as_bytes().to_vec())
                .bind(event.clone())
                .bind(property.clone());
        }
        statement.exec(executor).await?;
    }
    Ok(())
}

/// PostHog's type for a group property: booleans (and `"true"`, `"false"`), numbers, else text.
fn group_type(value: &serde_json::Value) -> Option<&'static str> {
    Some(match value {
        serde_json::Value::Bool(_) => "Boolean",
        serde_json::Value::String(text)
            if matches!(text.to_lowercase().as_str(), "true" | "false") =>
        {
            "Boolean"
        }
        serde_json::Value::Number(_) => "Numeric",
        _ => "String",
    })
}

/// PostHog's type for a property from its name and one value; `None` for null, arrays and objects.
pub fn detect_type(key: &str, raw: &RawValue) -> Option<&'static str> {
    let key = key.to_lowercase();
    let always_string = ["utm_", "$initial_utm_", "$feature/", "$survey_response"]
        .iter()
        .any(|prefix| key.starts_with(prefix))
        || [
            "$feature_flag_response",
            "$feature_flag_variant_key",
            "$mcp_protocol_version",
        ]
        .contains(&key.as_str());
    if always_string {
        return Some("String");
    }
    // "timestamp" isn't needed: it contains "time".
    let timed_name = ["time", "date", "_at", "-at", "createdat", "updatedat"]
        .iter()
        .any(|keyword| key.contains(keyword));
    let text = raw.get();
    match text.as_bytes().first() {
        Some(b'"') => {
            let value: String = serde_json::from_str(text).ok()?;
            if timed_name && likely_date(&value) {
                return Some("DateTime");
            }
            let value = value.trim();
            if ["true", "false", "TRUE", "FALSE"].contains(&value) {
                Some("Boolean")
            } else if likely_date(value) {
                Some("DateTime")
            } else {
                Some("String")
            }
        }
        Some(b'-' | b'0'..=b'9') => {
            let recent = text.parse::<u64>().ok().is_some_and(|seconds| {
                let now = jiff::Timestamp::now().as_second();
                i64::try_from(seconds).is_ok_and(|seconds| seconds >= now - SIX_MONTHS_SECS)
            });
            Some(if timed_name && recent {
                "DateTime"
            } else {
                "Numeric"
            })
        }
        Some(b't' | b'f') => Some("Boolean"),
        _ => None,
    }
}

static DATE_PREFIX: LazyLock<regex::Regex> = LazyLock::new(|| {
    regex::Regex::new(
        r"^(([0-9]{4}[/-][0-2][0-9][/-][0-3][0-9])|([0-2][0-9][/-][0-3][0-9][/-][0-9]{4}))([ T][0-2][0-9]:[0-6][0-9]:[0-6][0-9].*)?$",
    )
    .expect("a valid pattern")
});

fn likely_date(text: &str) -> bool {
    text.parse::<jiff::Timestamp>().is_ok()
        || jiff::fmt::rfc2822::parse(text).is_ok()
        || DATE_PREFIX.is_match(text)
}

/// The backfill of definitions from events stored before Oxtrail kept them.
const FILL: &str = "definitions";
/// Most events one fill step reads…
const FILL_EVENTS: i64 = 2_000;
/// …and most characters of their properties.
const FILL_CHARS: i64 = 16 * 1024 * 1024;

/// Adds the definitions of the next events in key order that the fill hasn't read, with its
/// progress, in one transaction; only the writer calls it. `Some(events read)` once all are.
pub async fn fill_step(db: &mut toasty::Db) -> toasty::Result<Option<u64>> {
    let progress = Backfill::filter_by_name(FILL).first().exec(db).await?;
    if progress.as_ref().is_some_and(|progress| progress.done) {
        return Ok(Some(0));
    }
    let after = progress.as_ref().and_then(|progress| progress.after);
    let from = after.map_or(String::new(), |_| "WHERE uuid > ?1".to_owned());
    let mut sizes = toasty::sql::query(format!(
        "SELECT uuid, CAST(length(properties) AS INTEGER) FROM events {from} \
         ORDER BY uuid LIMIT {FILL_EVENTS}"
    ))
    .column_types([Type::Bytes, Type::I64]);
    if let Some(after) = after {
        sizes = sizes.bind(after.as_bytes().to_vec());
    }
    let mut total = 0;
    let mut last = None;
    for row in sizes.exec(db).await? {
        let Value::Record(record) = row else { continue };
        let [Value::Bytes(id), Value::I64(chars)] = record.fields.as_slice() else {
            continue;
        };
        if last.is_some() && total + chars > FILL_CHARS {
            break;
        }
        total += chars;
        last = uuid::Uuid::from_slice(id).ok();
    }
    let Some(last) = last else {
        save_fill(db, progress.is_some(), after, true).await?;
        return Ok(Some(0));
    };
    let mut rows = toasty::sql::query(format!(
        "SELECT project_id, CAST(event AS TEXT), CAST(received_at_ms AS INTEGER), \
         CAST(properties AS TEXT) FROM events {} uuid <= ?{} ORDER BY uuid",
        if after.is_some() {
            "WHERE uuid > ?1 AND"
        } else {
            "WHERE"
        },
        if after.is_some() { 2 } else { 1 },
    ))
    .column_types([Type::Bytes, Type::String, Type::I64, Type::String]);
    if let Some(after) = after {
        rows = rows.bind(after.as_bytes().to_vec());
    }
    let rows = rows.bind(last.as_bytes().to_vec()).exec(db).await?;
    let mut sightings = Sightings::default();
    for row in &rows {
        let Value::Record(record) = row else { continue };
        if let [
            Value::Bytes(project),
            Value::String(event),
            Value::I64(at),
            Value::String(properties),
        ] = record.fields.as_slice()
            && let Ok(project) = uuid::Uuid::from_slice(project)
        {
            sightings.add(project, event, properties, *at);
        }
    }
    let mut tx = db.transaction().await?;
    store(&mut tx, &sightings).await?;
    save_fill(&mut tx, progress.is_some(), Some(last), false).await?;
    tx.commit().await?;
    Ok(None)
}

async fn save_fill(
    executor: &mut dyn toasty::Executor,
    exists: bool,
    after: Option<uuid::Uuid>,
    done: bool,
) -> toasty::Result<()> {
    if exists {
        Backfill::update_by_name(FILL)
            .after(after)
            .done(done)
            .exec(executor)
            .await
    } else {
        toasty::create!(Backfill {
            name: FILL.to_owned(),
            after,
            done,
        })
        .exec(executor)
        .await
        .map(drop)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn detect(key: &str, value: &str) -> Option<&'static str> {
        let raw: Box<RawValue> = serde_json::from_str(value).unwrap();
        detect_type(key, &raw)
    }

    #[test]
    fn types_as_posthog_decides_them() {
        assert_eq!(detect("price", "12"), Some("Numeric"));
        assert_eq!(detect("price", "-1.5"), Some("Numeric"));
        assert_eq!(detect("plan", "\"pro\""), Some("String"));
        assert_eq!(detect("flag", "true"), Some("Boolean"));
        assert_eq!(detect("flag", "\" TRUE \""), Some("Boolean"));
        assert_eq!(detect("utm_source", "12"), Some("String"));
        assert_eq!(detect("$feature/beta", "false"), Some("String"));
        assert_eq!(
            detect("signed_up", "\"2026-11-30T10:00:00Z\""),
            Some("DateTime")
        );
        assert_eq!(detect("day", "\"2026-11-30\""), Some("DateTime"));
        assert_eq!(detect("day", "\"11/30/2026\""), Some("DateTime"));
        assert_eq!(detect("day", "\"30/11/2026\""), Some("String"));
        let now = jiff::Timestamp::now().as_second();
        assert_eq!(detect("created_at", &now.to_string()), Some("DateTime"));
        assert_eq!(detect("count", &now.to_string()), Some("Numeric"));
        assert_eq!(detect("created_at", "12"), Some("Numeric"));
        assert_eq!(detect("tags", "[\"a\"]"), None);
        assert_eq!(detect("nothing", "null"), None);
    }

    #[test]
    fn an_event_records_its_name_properties_and_person_properties() {
        let project = uuid::Uuid::nil();
        let mut sightings = Sightings::default();
        let properties = r#"{"price": 12, "$set": {"email": "a@example.com"},
            "$feature/beta": true, "$group_0": "acme", "list": [1]}"#;
        sightings.add(project, "purchase", properties, 2_000);
        sightings.add(project, "purchase", r#"{"list": "a"}"#, 1_000);
        assert_eq!(
            sightings.events[&(project, "purchase".into())],
            (1_000, 2_000)
        );
        let property = |kind, name: &str| sightings.properties[&(project, kind, name.to_owned())];
        assert_eq!(property(EVENT_PROPERTY, "price"), Some("Numeric"));
        assert_eq!(property(EVENT_PROPERTY, "list"), Some("String"));
        assert_eq!(property(EVENT_PROPERTY, "$feature/beta"), Some("String"));
        assert_eq!(property(PERSON_PROPERTY, "email"), Some("String"));
        assert!(
            !sightings
                .properties
                .contains_key(&(project, EVENT_PROPERTY, "$set".into()))
        );
        assert!(
            !sightings
                .properties
                .contains_key(&(project, EVENT_PROPERTY, "$group_0".into()))
        );
        let pair = |name: &str| (project, "purchase".to_owned(), name.to_owned());
        assert!(sightings.pairs.contains(&pair("price")));
        assert!(!sightings.pairs.contains(&pair("$feature/beta")));
    }

    #[test]
    fn a_group_set_defines_only_for_types_0_to_4_and_within_the_cap() {
        let project = uuid::Uuid::nil();
        let set = |count: usize| -> serde_json::Map<String, serde_json::Value> {
            (0..count)
                .map(|at| (format!("k{at}"), serde_json::json!(1)))
                .collect()
        };
        let mut sightings = Sightings::default();
        for index in [-9, -8, -1, 5, i64::MAX] {
            sightings.group(project, index, &set(1));
        }
        assert!(sightings.is_empty());
        sightings.group(project, 4, &set(MAX_UPDATES + 1));
        assert!(sightings.is_empty());
        sightings.group(project, 4, &set(MAX_UPDATES));
        assert_eq!(sightings.properties.len(), MAX_UPDATES);
        assert!(
            sightings
                .properties
                .contains_key(&(project, GROUP_KINDS + 4, "k0".to_owned()))
        );
    }

    #[test]
    fn known_definitions_are_not_written_again() {
        let project = uuid::Uuid::nil();
        let mut known = Known::default();
        let batch = |at: i64, value: &str| {
            let mut sightings = Sightings::default();
            sightings.add(project, "purchase", &format!(r#"{{"price": {value}}}"#), at);
            sightings
        };
        let first = known.unknown(batch(1_000, "null"));
        assert_eq!((first.events.len(), first.properties.len()), (1, 1));
        known.remember(&first);
        // Within the same hour, and with no type yet to add, there's nothing new.
        assert!(known.unknown(batch(2_000, "null")).is_empty());
        let typed = known.unknown(batch(3_000, "12"));
        assert_eq!((typed.events.len(), typed.properties.len()), (0, 1));
        known.remember(&typed);
        assert!(known.unknown(batch(4_000, "\"text\"")).is_empty());
        let later = known.unknown(batch(LAST_SEEN_PERIOD_MS + 1, "12"));
        assert_eq!((later.events.len(), later.properties.len()), (1, 0));
    }
}
