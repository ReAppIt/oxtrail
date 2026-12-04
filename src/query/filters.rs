//! Property filters and property reads as SQL over `events e` and `people p` (docs/compat/query.md §4).

use std::collections::BTreeSet;

use serde_json::Value;

use super::QueryError;
use crate::api::rows::{Binds, escape_like};

/// The longest `regex` / `not_regex` pattern in bytes; Turso compiles it again for every row it tests.
const MAX_REGEX_BYTES: usize = 1024;
/// The most bytes of `regex` / `not_regex` patterns in all of one request's filters.
const MAX_REQUEST_REGEX_BYTES: usize = 4096;
/// The most values one property filter compares with.
pub const MAX_FILTER_VALUES: usize = 100;
/// The most property filters in all of one request's lists and groups.
pub const MAX_FILTERS: usize = 200;
/// The most values in all of one request's property filters.
pub const MAX_REQUEST_VALUES: usize = 1_000;
/// The deepest property groups (`{"type": "AND"|"OR", "values": [...]}`) nest.
pub const MAX_GROUP_DEPTH: usize = 4;
/// The most items in a list of IDs or names a request matches exactly, such as `session_ids`.
pub const MAX_LIST_ITEMS: usize = 1_000;
/// The most pattern tests a request makes of each row it reads: values of [`TESTING_OPERATORS`], counted once for
/// each series or step they apply to.
pub const MAX_PATTERN_TESTS: usize = 100;
/// Operators whose each value is a test of the row's property: Turso runs them per row and per value.
const TESTING_OPERATORS: &[&str] = &["regex", "not_regex", "icontains", "not_icontains"];

/// Refuses a request whose property filters, found anywhere in `request` (objects with a text `key`), pass
/// [`MAX_FILTERS`], [`MAX_FILTER_VALUES`], [`MAX_REQUEST_VALUES`], [`MAX_PATTERN_TESTS`] (each counted once), or 1 KiB
/// a regex and 4 KiB of regexes together; pass all of one request's filters in one call.
pub fn filter_budget<'a>(request: impl IntoIterator<Item = &'a Value>) -> Result<(), QueryError> {
    let mut stack: Vec<&Value> = request.into_iter().collect();
    let (mut regex, mut filters, mut values, mut tests) = (0, 0, 0, 0);
    while let Some(value) = stack.pop() {
        match value {
            Value::Array(items) => stack.extend(items),
            Value::Object(object) => {
                if let Some(key) = object.get("key").and_then(Value::as_str) {
                    let texts = filter_texts(value);
                    tests += leaf_tests(object);
                    filters += 1;
                    values += texts.len();
                    within_values(key, texts.len())?;
                    if let Some("regex" | "not_regex") =
                        object.get("operator").and_then(Value::as_str)
                    {
                        for pattern in &texts {
                            regex += regex_bytes(key, pattern)?;
                        }
                    }
                }
                stack.extend(object.values());
            }
            _ => {}
        }
    }
    if regex > MAX_REQUEST_REGEX_BYTES {
        return Err(QueryError::new(format!(
            "The regex filters' patterns are {regex} bytes in all; one request can have at most {MAX_REQUEST_REGEX_BYTES}."
        )));
    }
    if filters > MAX_FILTERS {
        return Err(QueryError::new(format!(
            "The request has {filters} property filters; one request can have at most {MAX_FILTERS}."
        )));
    }
    if values > MAX_REQUEST_VALUES {
        return Err(QueryError::new(format!(
            "The request's property filters compare with {values} values in all; one request can have at most \
             {MAX_REQUEST_VALUES}."
        )));
    }
    within_pattern_tests(tests)
}

/// How many pattern tests (see [`MAX_PATTERN_TESTS`]) the property filters in `filters` make of each row.
pub fn pattern_tests(filters: Option<&Value>) -> usize {
    let mut stack: Vec<&Value> = filters.into_iter().collect();
    let mut tests = 0;
    while let Some(value) = stack.pop() {
        match value {
            Value::Array(items) => stack.extend(items),
            Value::Object(object) => match object.get("key").and_then(Value::as_str) {
                Some(_) => tests += leaf_tests(object),
                None => stack.extend(object.values()),
            },
            _ => {}
        }
    }
    tests
}

/// How deep `filters` nest: a list or a group is one level more than its deepest item, a filter none.
fn levels(filters: &Value) -> usize {
    let items = match filters {
        Value::Array(items) => items,
        Value::Object(object)
            if matches!(
                object.get("type").and_then(Value::as_str),
                Some("AND" | "OR")
            ) =>
        {
            match object.get("values").and_then(Value::as_array) {
                Some(items) => items,
                None => return 1,
            }
        }
        _ => return 0,
    };
    1 + items.iter().map(levels).max().unwrap_or(0)
}

fn leaf_tests(filter: &serde_json::Map<String, Value>) -> usize {
    match filter.get("operator").and_then(Value::as_str) {
        Some(operator) if TESTING_OPERATORS.contains(&operator) => {
            filter_texts(&Value::Object(filter.clone())).len().max(1)
        }
        _ => 0,
    }
}

/// Refuses a request that makes more than [`MAX_PATTERN_TESTS`] pattern tests of each row it reads.
pub fn within_pattern_tests(tests: usize) -> Result<(), QueryError> {
    if tests > MAX_PATTERN_TESTS {
        return Err(QueryError::new(format!(
            "The request's filters test each row {tests} times (regex, not_regex, icontains and not_icontains \
             values, once for each series or step they apply to); one request can test each row at most \
             {MAX_PATTERN_TESTS} times."
        )));
    }
    Ok(())
}

fn within_values(key: &str, count: usize) -> Result<(), QueryError> {
    if count > MAX_FILTER_VALUES {
        return Err(QueryError::new(format!(
            "The filter on {key:?} has {count} values; a filter can have at most {MAX_FILTER_VALUES}."
        )));
    }
    Ok(())
}

/// Refuses a list of IDs or names (`what`, such as `session_ids`) longer than [`MAX_LIST_ITEMS`].
pub fn within_list(what: &str, count: usize) -> Result<(), QueryError> {
    if count > MAX_LIST_ITEMS {
        return Err(QueryError::new(format!(
            "`{what}` has {count} items; it can have at most {MAX_LIST_ITEMS}."
        )));
    }
    Ok(())
}

/// `parts` joined by `join` (` AND `, ` OR `, ` + `) as a balanced tree in brackets, so the expression's height grows
/// with the logarithm of their number: Turso refuses an expression over 100 levels high.
pub fn balanced(parts: &[String], join: &str) -> String {
    match parts {
        [] => String::new(),
        [one] => one.clone(),
        _ => {
            let (left, right) = parts.split_at(parts.len() / 2);
            format!("({}{join}{})", balanced(left, join), balanced(right, join))
        }
    }
}

/// A `regex` / `not_regex` pattern's length, refused over 1 KiB.
fn regex_bytes(key: &str, pattern: &str) -> Result<usize, QueryError> {
    if pattern.len() > MAX_REGEX_BYTES {
        return Err(QueryError::new(format!(
            "The regex for {key:?} is {} bytes; it can be at most {MAX_REGEX_BYTES}.",
            pattern.len()
        )));
    }
    Ok(pattern.len())
}

/// Operators that match any of a filter's patterns (`not_` ones: none of them).
const PATTERN_OPERATORS: &[&str] = &[
    "icontains",
    "not_icontains",
    "regex",
    "not_regex",
    "starts_with",
    "ends_with",
    "not_starts_with",
    "not_ends_with",
];

/// Whether a filter's `(key, operator, values)` may read the stored column of its key.
pub type StoredFilter = fn(&str, &str, &[String]) -> bool;

/// The stored-text column that holds an event property, if any.
pub type StoredColumn = fn(&str) -> Option<String>;

/// One statement under construction: its parameters, and whether it reads person properties.
pub struct Sql {
    pub binds: Binds,
    pub person: bool,
    /// Why event properties can't be read, when the statement has no `events e`.
    pub no_events: Option<&'static str>,
    /// Group type indexes whose groups a filter or breakdown reads, joined as `g<index>`.
    pub groups: BTreeSet<i64>,
    /// The stored-text column, if any, that holds an event property, so it is read there and not from `e`.
    pub columns: Option<StoredColumn>,
    /// Whether a filter reads that column; one it refuses reads `e`.
    pub stored_filter: Option<StoredFilter>,
    /// The stored column of a key on `x`, and rows `x` holding every value the statement reads (`web_views x WHERE
    /// …`): a regex then runs once per distinct value, since Turso compiles it again for every row.
    pub values_from: Option<(StoredColumn, String)>,
    /// A filter or breakdown reads `events e`.
    pub events: bool,
    /// How many `values_from` sets the conditions so far test.
    sets: usize,
}

impl Sql {
    pub fn new(project: uuid::Uuid) -> Self {
        Self {
            binds: Binds::new(project),
            person: false,
            no_events: None,
            groups: BTreeSet::new(),
            columns: None,
            stored_filter: None,
            values_from: None,
            events: false,
            sets: 0,
        }
    }

    /// `LEFT JOIN`s of the groups the statement reads, for the events of `events` (such as `e`).
    pub fn group_joins(&self, events: &str) -> String {
        self.groups
            .iter()
            .map(|index| {
                format!(
                    " LEFT JOIN \"groups\" g{index} ON g{index}.project_id = {events}.project_id \
                     AND g{index}.group_type_index = {index} \
                     AND g{index}.group_key = {}",
                    group_key(events, *index)
                )
            })
            .collect()
    }

    /// A property of the event (`"event"`) or of its person (`"person"`).
    pub fn property(&mut self, kind: &str, key: &str) -> Result<Property, QueryError> {
        self.read(kind, key, true)
    }

    /// [`Sql::property`]; without `stored`, an event property is read from `e` even when a column holds it.
    fn read(&mut self, kind: &str, key: &str, stored: bool) -> Result<Property, QueryError> {
        let json = match kind {
            "event" => match self.no_events {
                Some(why) => return Err(QueryError::new(why)),
                None => {
                    if let Some(column) = self
                        .columns
                        .filter(|_| stored)
                        .and_then(|columns| columns(key))
                    {
                        return Ok(Property::stored(&column));
                    }
                    self.events = true;
                    "e.properties"
                }
            },
            "person" => {
                self.person = true;
                "p.properties"
            }
            // Logs (`log_records l`): attributes, resource attributes, and the row's own fields.
            "log_attribute" => "l.attributes",
            "log_resource_attribute" => crate::logs::api::RESOURCE_ATTRIBUTES,
            "group" => {
                return Err(QueryError::new("A group property needs a group_type_index"));
            }
            "log" => {
                let column = match key {
                    "message" => "l.body",
                    "severity_level" => "l.severity_text",
                    "service_name" => "l.service_name",
                    "trace_id" => "l.trace_id",
                    "span_id" => "l.span_id",
                    "event_name" => "l.event_name",
                    other => {
                        return Err(QueryError::new(format!(
                            "Logs can't be filtered by {other:?}."
                        )));
                    }
                };
                return Ok(Property {
                    json: column.to_owned(),
                    path: String::new(),
                    column: true,
                    stored: false,
                });
            }
            // A recording's console lines (`recording_console_logs c`): PostHog's `log_entry` filters.
            "log_entry" => {
                let column = match key {
                    "level" => "c.level",
                    "message" => "c.message",
                    other => {
                        return Err(QueryError::new(format!(
                            "Console logs can't be filtered by {other:?}."
                        )));
                    }
                };
                return Ok(Property {
                    json: column.to_owned(),
                    path: String::new(),
                    column: true,
                    stored: false,
                });
            }
            // Recordings (`recordings r`): PostHog's `type: "recording"` filters.
            "recording" => {
                let column = match key {
                    "duration" => "((r.end_ms - r.start_ms) / 1000)",
                    "active_seconds" => "(r.active_ms / 1000)",
                    "inactive_seconds" => {
                        "max((r.end_ms - r.start_ms) / 1000 - r.active_ms / 1000, 0)"
                    }
                    "click_count" => "r.click_count",
                    "keypress_count" => "r.keypress_count",
                    "mouse_activity_count" => "r.mouse_activity_count",
                    "console_log_count" => "r.console_log_count",
                    "console_warn_count" => "r.console_warn_count",
                    "console_error_count" => "r.console_error_count",
                    "snapshot_source" => "r.snapshot_source",
                    "snapshot_library" => "r.snapshot_library",
                    "start_url" => "r.first_url",
                    other => {
                        return Err(QueryError::new(format!(
                            "Recordings can't be filtered by {other:?}."
                        )));
                    }
                };
                return Ok(Property {
                    json: column.to_owned(),
                    path: String::new(),
                    column: true,
                    stored: false,
                });
            }
            other => {
                return Err(QueryError::new(format!(
                    "{other} properties aren't supported yet: use event or person properties."
                )));
            }
        };
        if key.contains('"') {
            return Err(QueryError::new(format!(
                "The property name {key:?} can't contain a double quote."
            )));
        }
        let path = self.binds.text(&format!("$.\"{key}\""));
        Ok(Property {
            json: json.to_owned(),
            path,
            column: false,
            stored: false,
        })
    }

    /// [`Property::text`] of [`Sql::property`] with every byte: a stored value that may have been cut is read from
    /// the JSON of its event, `events` by the uuid of `e`.
    pub fn whole_text(&mut self, kind: &str, key: &str) -> Result<String, QueryError> {
        let property = self.property(kind, key)?;
        let text = property.text();
        if !property.stored {
            return Ok(text);
        }
        let json = Property {
            json: "x.properties".to_owned(),
            path: self.binds.text(&format!("$.\"{key}\"")),
            column: false,
            stored: false,
        };
        let cut = format!("octet_length({text}) > {}", crate::web::MAX_TEXT - 4);
        // The subquery repeats the test: Turso runs it on every row, whatever the CASE says.
        Ok(format!(
            "(CASE WHEN {cut} THEN (SELECT {} FROM events x WHERE {cut} AND x.uuid = e.uuid) ELSE {text} END)",
            json.text()
        ))
    }

    /// A current property of the group at `index` the event names, read through its `g<index>` join;
    /// `$group_key` is the key itself.
    pub fn group_property(&mut self, index: i64, key: &str) -> Result<Property, QueryError> {
        if !(0..crate::groups::MAX_GROUP_TYPES).contains(&index) {
            return Err(QueryError::new(format!(
                "group_type_index {index} isn't one of 0 to 4."
            )));
        }
        if let Some(why) = self.no_events {
            return Err(QueryError::new(why));
        }
        self.events = true;
        if key == "$group_key" {
            return Ok(Property {
                json: group_key("e", index),
                path: String::new(),
                column: true,
                stored: false,
            });
        }
        if key.contains('"') {
            return Err(QueryError::new(format!(
                "The property name {key:?} can't contain a double quote."
            )));
        }
        self.groups.insert(index);
        let path = self.binds.text(&format!("$.\"{key}\""));
        Ok(Property {
            json: format!("g{index}.properties"),
            path,
            column: false,
            stored: false,
        })
    }

    /// `properties`: a list (all must match), or `{"type": "AND"|"OR", "values": [...]}` groups nested at most
    /// [`MAX_GROUP_DEPTH`] deep. The condition stands alone: it needs no brackets around it.
    pub fn condition(&mut self, filters: &Value) -> Result<Option<String>, QueryError> {
        let depth = levels(filters);
        if depth > MAX_GROUP_DEPTH {
            return Err(QueryError::new(format!(
                "Property groups nest {depth} deep; they can nest at most {MAX_GROUP_DEPTH}."
            )));
        }
        let sets = self.sets;
        let condition = self.nested(filters)?;
        // One opaque term: past a few terms Turso guesses so few rows that it builds a set again for each row.
        Ok(condition.map(|condition| match self.sets > sets {
            true => format!("+({condition})"),
            false => condition,
        }))
    }

    fn nested(&mut self, filters: &Value) -> Result<Option<String>, QueryError> {
        match filters {
            Value::Null => Ok(None),
            Value::Array(items) => self.combine(items, " AND "),
            Value::Object(object) => match object.get("type").and_then(Value::as_str) {
                Some(kind @ ("AND" | "OR")) => {
                    let items = object
                        .get("values")
                        .and_then(Value::as_array)
                        .map(Vec::as_slice)
                        .unwrap_or_default();
                    self.combine(items, if kind == "AND" { " AND " } else { " OR " })
                }
                _ => self.leaf(filters).map(Some),
            },
            _ => Err(QueryError::new(
                "`properties` must be a list or a group of filters.",
            )),
        }
    }

    fn combine(&mut self, items: &[Value], join: &str) -> Result<Option<String>, QueryError> {
        let mut parts = Vec::new();
        for item in items {
            if let Some(part) = self.nested(item)? {
                parts.push(part);
            }
        }
        Ok((!parts.is_empty()).then(|| balanced(&parts, join)))
    }

    fn leaf(&mut self, filter: &Value) -> Result<String, QueryError> {
        let kind = filter
            .get("type")
            .and_then(Value::as_str)
            .unwrap_or("event");
        let key = filter
            .get("key")
            .and_then(Value::as_str)
            .ok_or_else(|| QueryError::new("Every property filter needs a `key`."))?;
        let operator = filter
            .get("operator")
            .and_then(Value::as_str)
            .unwrap_or("exact");
        let mut texts = filter_texts(filter);
        within_values(key, texts.len())?;
        // PostHog writes an empty list into its `ILIKE` pattern as `[]`.
        if matches!(operator, "icontains" | "not_icontains")
            && filter
                .get("value")
                .and_then(Value::as_array)
                .is_some_and(Vec::is_empty)
        {
            texts.push("[]".to_owned());
        }
        let unbound = self.binds.mark();
        let property = if kind == "group" {
            let index = filter
                .get("group_type_index")
                .and_then(Value::as_i64)
                .ok_or_else(|| QueryError::new("A group property needs a group_type_index"))?;
            self.group_property(index, key)?
        } else {
            let stored = self
                .stored_filter
                .is_none_or(|stored| stored(key, operator, &texts));
            self.read(kind, key, stored)?
        };
        // No pattern matches every row; the property's unused path must not stay bound.
        if texts.is_empty() && PATTERN_OPERATORS.contains(&operator) {
            self.binds.rewind(unbound);
            return Ok("1".to_owned());
        }
        let text = property.text();
        let json_type = property.json_type();
        let values = (self.values_from.as_ref())
            .filter(|_| property.stored)
            .and_then(|(column, rows)| Some((column(key)?, rows.clone())));
        if matches!(operator, "regex" | "not_regex") {
            for pattern in &texts {
                regex_bytes(key, pattern)?;
                // Turso's `regexp` compiles the same way, and answers NULL for a pattern that fails.
                if regex::Regex::new(pattern).is_err() {
                    return Err(QueryError::new(format!(
                        "Invalid regular expression: '{pattern}'"
                    )));
                }
            }
        }

        let condition = match operator {
            "exact" | "in" if texts.is_empty() => format!("{text} IS NULL"),
            "exact" | "in" => format!("{text} IN ({})", self.list(&texts)),
            "is_not" | "not_in" if texts.is_empty() => format!("{text} IS NOT NULL"),
            "is_not" | "not_in" => {
                format!("({text} IS NULL OR {text} NOT IN ({}))", self.list(&texts))
            }
            // Turso's `lower` changes ASCII letters only, as `to_ascii_lowercase` does.
            "icontains" => self.each(&texts, " OR ", |binds, value| {
                let value = binds.text(&value.to_ascii_lowercase());
                format!("instr(lower({text}), {value}) > 0")
            }),
            "not_icontains" => self.each(&texts, " AND ", |binds, value| {
                let value = binds.text(&value.to_ascii_lowercase());
                format!("({text} IS NULL OR instr(lower({text}), {value}) = 0)")
            }),
            "regex" | "not_regex" if values.is_some() => {
                let (column, rows) = values.expect("checked above");
                self.sets += 1;
                let negated = operator == "not_regex";
                let patterns = alternation(&texts);
                self.each(&patterns, if negated { " AND " } else { " OR " }, |binds, value| {
                    // Not `IN`: Turso scans the whole set for a NULL on every value it doesn't find.
                    let matching = format!(
                        "EXISTS (SELECT 1 FROM (SELECT t.v FROM (SELECT DISTINCT {column} AS v FROM {rows}) t \
                         WHERE t.v REGEXP {}) m WHERE m.v = {text})",
                        binds.text(value)
                    );
                    if negated {
                        format!("({text} IS NULL OR NOT {matching})")
                    } else {
                        matching
                    }
                })
            }
            "regex" => self.each(&alternation(&texts), " OR ", |binds, value| {
                format!("{text} REGEXP {}", binds.text(value))
            }),
            "not_regex" => self.each(&alternation(&texts), " AND ", |binds, value| {
                format!(
                    "({text} IS NULL OR NOT ({text} REGEXP {}))",
                    binds.text(value)
                )
            }),
            "not_starts_with" | "not_ends_with" => {
                let pattern = |value: &str| {
                    if operator == "not_starts_with" {
                        format!("{}%", escape_like(value))
                    } else {
                        format!("%{}", escape_like(value))
                    }
                };
                self.each(&texts, " AND ", |binds, value| {
                    format!(
                        "({text} IS NULL OR {text} NOT LIKE {} ESCAPE '\\')",
                        binds.text(&pattern(value))
                    )
                })
            }
            "starts_with" => self.each(&texts, " OR ", |binds, value| {
                format!(
                    "{text} LIKE {} ESCAPE '\\'",
                    binds.text(&format!("{}%", escape_like(value)))
                )
            }),
            "ends_with" => self.each(&texts, " OR ", |binds, value| {
                format!(
                    "{text} LIKE {} ESCAPE '\\'",
                    binds.text(&format!("%{}", escape_like(value)))
                )
            }),
            "gt" | "gte" | "lt" | "lte" => {
                let number = texts
                    .first()
                    .and_then(|text| text.trim().parse::<f64>().ok())
                    .ok_or_else(|| {
                        QueryError::new(format!("The {operator} filter on {key:?} needs a number."))
                    })?;
                let sign = match operator {
                    "gt" => ">",
                    "gte" => ">=",
                    "lt" => "<",
                    _ => "<=",
                };
                format!("{} {sign} {}", property.number(), self.binds.real(number))
            }
            "is_set" => format!("({json_type} IS NOT NULL AND {json_type} <> 'null')"),
            "is_not_set" => format!("({json_type} IS NULL OR {json_type} = 'null')"),
            other => {
                return Err(QueryError::new(format!(
                    "The {other:?} operator isn't supported yet."
                )));
            }
        };
        Ok(condition)
    }

    fn list(&mut self, texts: &[String]) -> String {
        texts
            .iter()
            .map(|text| self.binds.text(text))
            .collect::<Vec<_>>()
            .join(", ")
    }

    fn each(
        &mut self,
        texts: &[String],
        join: &str,
        mut part: impl FnMut(&mut Binds, &str) -> String,
    ) -> String {
        let parts: Vec<String> = texts
            .iter()
            .map(|text| part(&mut self.binds, text))
            .collect();
        balanced(&parts, join)
    }
}

/// `patterns` as one regex that matches where any of them does, so a row's property is read and tested once; a
/// pattern that sets the `x` flag stays alone, since its comment could run on into the next.
fn alternation(patterns: &[String]) -> Vec<String> {
    let verbose = |pattern: &str| {
        pattern.split("(?").skip(1).any(|flags| {
            let flags = flags.split([')', ':']).next().unwrap_or_default();
            flags.contains('x')
                && flags
                    .chars()
                    .all(|flag| flag.is_ascii_alphabetic() || flag == '-')
        })
    };
    let (alone, joined): (Vec<&String>, Vec<&String>) =
        patterns.iter().partition(|pattern| verbose(pattern));
    let mut out: Vec<String> = alone.into_iter().cloned().collect();
    let combined = (joined.iter())
        .map(|pattern| format!("(?:{pattern})"))
        .collect::<Vec<_>>()
        .join("|");
    // Two invalid patterns can join into a valid one, and past the size limit a valid set joins into an invalid one.
    let valid = |pattern: &str| regex::Regex::new(pattern).is_ok();
    match joined.as_slice() {
        [] => {}
        [one] => out.push((*one).clone()),
        many if many.iter().all(|pattern| valid(pattern)) && valid(&combined) => out.push(combined),
        many => out.extend(many.iter().map(|pattern| (*pattern).clone())),
    }
    out
}

/// The texts a filter compares with: its `value`, or each item of a list.
fn filter_texts(filter: &Value) -> Vec<String> {
    match filter.get("value") {
        None | Some(Value::Null) => Vec::new(),
        Some(Value::Array(items)) => items.iter().filter_map(scalar_text).collect(),
        Some(value) => scalar_text(value).into_iter().collect(),
    }
}

/// A filter value as the text it's compared with: `true`, `12`, `Chrome`.
fn scalar_text(value: &Value) -> Option<String> {
    match value {
        Value::String(text) => Some(text.clone()),
        Value::Number(number) => Some(number.to_string()),
        Value::Bool(flag) => Some(flag.to_string()),
        _ => None,
    }
}

/// A JSON property read: the column and the bound path.
pub struct Property {
    json: String,
    path: String,
    /// A plain text column (`json`), not a JSON path into one.
    column: bool,
    /// A column holding `text()` of a JSON property, `''` included, so it reads as that property does.
    stored: bool,
}

impl Property {
    fn stored(column: &str) -> Self {
        Self {
            json: column.to_owned(),
            path: String::new(),
            column: true,
            stored: true,
        }
    }

    pub fn json_type(&self) -> String {
        if self.stored {
            return format!(
                "(CASE WHEN {} IS NULL THEN NULL ELSE 'text' END)",
                self.json
            );
        }
        if self.column {
            return format!(
                "(CASE WHEN NULLIF({}, '') IS NULL THEN NULL ELSE 'text' END)",
                self.json
            );
        }
        format!("json_type({}, {})", self.json, self.path)
    }

    /// The value as text, booleans as `true`/`false`; NULL when missing or JSON null.
    pub fn text(&self) -> String {
        if self.stored {
            return self.json.clone();
        }
        if self.column {
            return format!("NULLIF({}, '')", self.json);
        }
        let (json, path) = (self.json.as_str(), &self.path);
        format!(
            "(CASE json_type({json}, {path}) WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' \
             ELSE CAST(json_extract({json}, {path}) AS TEXT) END)"
        )
    }

    /// The value as a number: JSON numbers, and text that holds only a number; NULL otherwise.
    pub fn number(&self) -> String {
        if self.column {
            let text = format!("trim({})", self.json);
            return format!(
                "(CASE WHEN {text} <> '' AND {text} NOT GLOB '*[^0-9.eE+-]*' THEN CAST({text} AS REAL) END)"
            );
        }
        let (json, path) = (self.json.as_str(), &self.path);
        format!(
            "(CASE json_type({json}, {path}) \
             WHEN 'integer' THEN CAST(json_extract({json}, {path}) AS REAL) \
             WHEN 'real' THEN CAST(json_extract({json}, {path}) AS REAL) \
             WHEN 'text' THEN (CASE WHEN trim(json_extract({json}, {path})) <> '' \
               AND trim(json_extract({json}, {path})) NOT GLOB '*[^0-9.eE+-]*' \
               THEN CAST(trim(json_extract({json}, {path})) AS REAL) END) END)"
        )
    }

    /// A breakdown value: text cut to 400 characters, with PostHog's sentinel for missing or empty.
    pub fn breakdown(&self) -> String {
        format!(
            "COALESCE(NULLIF(substr({}, 1, 400), ''), '{NULL_VALUE}')",
            self.text()
        )
    }
}

/// Properties read in two statements, parsing each JSON once: `inner` selects from the source rows, and
/// `outer[i]` reads property `i` from `inner` as `u`: JSON text (`true`) or a column's [`Property::number`].
pub struct ReadOnce {
    pub inner: Vec<String>,
    pub outer: Vec<(String, bool)>,
}

/// Reads `properties` as [`ReadOnce`] says; one property of a JSON column is read with `->`.
pub fn read_once(properties: &[&Property]) -> ReadOnce {
    let mut sources: Vec<(&str, Vec<&str>)> = Vec::new();
    let mut picks = Vec::new();
    let mut inner = Vec::new();
    for (at, property) in properties.iter().enumerate() {
        if property.column {
            inner.push(format!("{} AS c{at}", property.number()));
            picks.push(Err(at));
            continue;
        }
        let source = match sources.iter().position(|(json, _)| *json == property.json) {
            Some(source) => source,
            None => {
                sources.push((&property.json, Vec::new()));
                sources.len() - 1
            }
        };
        let paths = &mut sources[source].1;
        let path = match paths.iter().position(|path| *path == property.path) {
            Some(path) => path,
            None => {
                paths.push(&property.path);
                paths.len() - 1
            }
        };
        picks.push(Ok((source, path)));
    }
    // json_extract with several paths parses the JSON once and answers a JSON array of their values.
    for (at, (json, paths)) in sources.iter().enumerate() {
        inner.push(match paths.as_slice() {
            [path] => format!("({json} -> {path}) AS r{at}"),
            paths => format!("json_extract({json}, {}) AS r{at}", paths.join(", ")),
        });
    }
    let outer = picks
        .into_iter()
        .map(|pick| match pick {
            Ok((source, _)) if sources[source].1.len() == 1 => (format!("u.r{source}"), true),
            Ok((source, path)) => (format!("(u.r{source} -> '$[{path}]')"), true),
            Err(at) => (format!("u.c{at}"), false),
        })
        .collect();
    ReadOnce { inner, outer }
}

/// [`Property::number`] of a value that [`read_once`] read as JSON text into `json`.
pub fn number_of_json(json: &str) -> String {
    let text = format!("trim(json_extract({json}, '$'))");
    format!(
        "(CASE WHEN {json} IS NULL OR {json} IN ('null', 'true', 'false') OR {json} GLOB '[[{{]*' THEN NULL \
         WHEN {json} GLOB '\"*' THEN (CASE WHEN {text} <> '' AND {text} NOT GLOB '*[^0-9.eE+-]*' \
         THEN CAST({text} AS REAL) END) ELSE CAST({json} AS REAL) END)"
    )
}

/// [`Property::text`] of a value that [`read_once`] read as JSON text into `json`.
pub fn text_of_json(json: &str) -> String {
    format!(
        "(CASE {json} WHEN 'true' THEN 'true' WHEN 'false' THEN 'false' \
         ELSE CAST(json_extract({json}, '$') AS TEXT) END)"
    )
}

/// The person behind an event (`events e` joined to `person_distinct_ids d`), or its distinct ID without one.
/// (`hex(NULL)` is `''`, not NULL, so the person is tested first.)
pub const ACTOR: &str =
    "(CASE WHEN d.person_id IS NULL THEN 'd:' || e.distinct_id ELSE hex(d.person_id) END)";

/// The key of the group at `index` an event of `events` names (`$group_<index>`), as text.
pub fn group_key(events: &str, index: i64) -> String {
    format!("CAST(json_extract({events}.properties, '$.\"$group_{index}\"') AS TEXT)")
}

/// PostHog's breakdown value for "no value".
pub const NULL_VALUE: &str = "$$_posthog_breakdown_null_$$";
/// PostHog's breakdown value for the values past `breakdown_limit`.
pub const OTHER_VALUE: &str = "$$_posthog_breakdown_other_$$";

#[cfg(test)]
mod tests {
    use super::*;
    use toasty::stmt::Type;

    /// Reading a value once as JSON text gives what `Property::number` and `Property::text` read.
    #[tokio::test]
    async fn a_number_read_once_is_the_same_number() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let values = [
            "12",
            "-7",
            "1.5",
            "1e3",
            "-0.25E-2",
            "12345678901234567890",
            "-0.0",
            "0",
            "true",
            "false",
            "null",
            r#""12""#,
            r#"" 7.5 ""#,
            r#""1e3""#,
            r#""abc""#,
            r#""""#,
            r#""1-2""#,
            r#""\u0031\u0032""#,
            "{}",
            r#"{"a": 1}"#,
            "[1, 2]",
            "[]",
        ];
        for value in values {
            for json in [
                format!(r#"{{"y": 1, "x": {value}}}"#),
                r#"{"y": 1}"#.to_owned(),
            ] {
                for alone in [true, false] {
                    let mut sql = Sql::new(uuid::Uuid::nil());
                    let bound = sql.binds.text(&json);
                    let property = |path: &str, sql: &mut Sql| Property {
                        json: bound.clone(),
                        path: sql.binds.text(path),
                        column: false,
                        stored: false,
                    };
                    let x = property("$.\"x\"", &mut sql);
                    let read = if alone {
                        read_once(&[&x])
                    } else {
                        read_once(&[&property("$.\"y\"", &mut sql), &x])
                    };
                    let (once, text) = (number_of_json("t.j"), text_of_json("t.j"));
                    let statement = format!(
                        "SELECT CAST({} AS REAL), CAST({once} AS REAL), CAST({} AS TEXT), CAST({text} AS TEXT) \
                         FROM (SELECT {} AS j FROM (SELECT {}) u) t WHERE ?1 IS NOT NULL",
                        x.number(),
                        x.text(),
                        read.outer.last().unwrap().0,
                        read.inner.join(", ")
                    );
                    let types = [Type::F64, Type::F64, Type::String, Type::String];
                    let rows = sql.binds.query(&db, &statement, &types).await.unwrap();
                    assert_eq!(rows[0].float(0), rows[0].float(1), "{json} {alone}");
                    assert_eq!(
                        rows[0].optional_text(2),
                        rows[0].optional_text(3),
                        "{json} {alone}"
                    );
                    let expected = match value {
                        "12" | r#""12""# | r#""\u0031\u0032""# => Some(12.0),
                        r#"" 7.5 ""# => Some(7.5),
                        "true" | "null" | r#""abc""# | "{}" => None,
                        _ => rows[0].float(0),
                    };
                    if json.contains("\"x\"") {
                        assert_eq!(rows[0].float(1), expected, "{json} {alone}");
                    }
                }
            }
        }
    }
    /// One alternation of a filter's patterns matches in Turso exactly where any of the patterns does.
    #[tokio::test]
    async fn an_alternation_matches_where_any_of_its_patterns_does() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let pool = [
            "^a",
            "b$",
            "(?i)AB",
            "a|b",
            "^(?:x|y)$",
            "c.d",
            "(?i:Q)z",
            r"\d+",
            "^$",
            "",
            "(?x) a b # comment",
            "(?x:a b)",
            "[a-c]{2}",
            "é",
            "(?-i)A",
            r"\bword\b",
            "(?m)^z$",
            "(?s)z.z",
            r"\)",
        ];
        let texts = [
            "",
            "a",
            "ab",
            "AB",
            "xab",
            "c-d",
            "123",
            "x",
            "y",
            "Qz",
            "qz",
            "é",
            "word here",
            "A",
            "z\nz",
            "ba",
            "a b",
            "ab#",
            ")",
            "Ab",
        ];
        let mut cases: Vec<Vec<&str>> = vec![pool.to_vec()];
        for (i, first) in pool.iter().enumerate() {
            for (j, second) in pool.iter().enumerate().skip(i + 1) {
                cases.push(vec![first, second]);
                cases.extend(
                    pool.iter()
                        .skip(j + 1)
                        .map(|third| vec![*first, *second, *third]),
                );
            }
        }
        for case in cases {
            let patterns: Vec<String> = case.iter().map(|pattern| pattern.to_string()).collect();
            let joined = alternation(&patterns);
            assert!(joined.len() <= patterns.len());
            let mut sql = Sql::new(uuid::Uuid::nil());
            let rows: Vec<String> = texts
                .iter()
                .map(|text| format!("SELECT {} AS t", sql.binds.text(text)))
                .collect();
            let mut any = |patterns: &[String]| {
                let tests: Vec<String> = patterns
                    .iter()
                    .map(|pattern| format!("t REGEXP {}", sql.binds.text(pattern)))
                    .collect();
                tests.join(" OR ")
            };
            let (each, once) = (any(&patterns), any(&joined));
            let statement = format!(
                "SELECT t, ({each}), ({once}) FROM ({}) WHERE ?1 IS NOT NULL",
                rows.join(" UNION ALL ")
            );
            let types = [Type::String, Type::I64, Type::I64];
            let rows = sql.binds.query(&db, &statement, &types).await.unwrap();
            for row in rows {
                assert_eq!(
                    row.int(1),
                    row.int(2),
                    "{:?} on {:?} as {joined:?}",
                    case,
                    row.text(0)
                );
            }
        }
        let invalid = [r"a\".to_owned(), "b)".to_owned()];
        assert_eq!(alternation(&invalid), invalid);
    }

    /// Turso's `lower` changes ASCII letters only, so a value lowered once in Rust compares as `lower(value)` did.
    #[tokio::test]
    async fn turso_lowers_as_to_ascii_lowercase_does() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        for value in [
            "ÀÉÎ Straße ÄB",
            "İSTANBUL",
            "ǅemal",
            "\u{212A}elvin",
            "ΣΑΣ",
            "MiXeD 123 _%",
            "",
        ] {
            let mut sql = Sql::new(uuid::Uuid::nil());
            let statement = format!(
                "SELECT lower({}) WHERE ?1 IS NOT NULL",
                sql.binds.text(value)
            );
            let rows = sql
                .binds
                .query(&db, &statement, &[Type::String])
                .await
                .unwrap();
            assert_eq!(rows[0].text(0), value.to_ascii_lowercase(), "{value}");
        }
    }
}
