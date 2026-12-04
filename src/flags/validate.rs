//! Ported from PostHog's `filters_schema.py`, `filters_validation.py`, `reserved_variant_keys.py`,
//! `api/feature_flag.py`, `posthog/models/tag.py` and `posthog/models/property/property.py` (MIT), see
//! THIRD_PARTY_NOTICES.md. The checks a flag write passes, and Oxtrail's bounds.

use std::collections::{HashMap, HashSet};

use serde_json::{Map, Value};

use super::matching;
use super::model::{CompiledRegex, Operator};

/// Live flags in one project (PostHog's `MAX_FEATURE_FLAGS_PER_TEAM`).
pub const MAX_FLAGS: usize = 2_000;
/// A flag's `filters` as compact JSON (PostHog's `MAX_FEATURE_FLAG_FILTER_SIZE_BYTES`).
pub const MAX_FILTERS_BYTES: usize = 512 * 1024;
/// Bytes all live flags of one project hold together once compiled (`Flag::weight`).
pub const MAX_PROJECT_WEIGHT: usize = 8 * 1024 * 1024;
pub const MAX_CONDITIONS: usize = 100;
pub const MAX_PROPERTIES: usize = 50;
pub const MAX_VALUES: usize = 1_000;
pub const MAX_VARIANTS: usize = 100;
/// One payload as its JSON text.
pub const MAX_PAYLOAD_BYTES: usize = 256 * 1024;
pub const MAX_REGEX_BYTES: usize = 1_024;
pub const MAX_FLAG_REGEX_BYTES: usize = 4_096;
/// Steps in the longest chain of flag dependencies, a step going from a flag to one it depends on.
pub const MAX_DEPENDENCY_DEPTH: usize = 20;
/// A flag key and a variant key, in characters.
pub const MAX_KEY_CHARS: usize = 400;
/// A flag's `name` (its description), in characters.
pub const MAX_NAME_CHARS: usize = 4_000;
pub const MAX_TAGS: usize = 100;
pub const MAX_EVALUATION_CONTEXTS: usize = 100;
/// A tag or an evaluation context, in characters (PostHog's `Tag.name`).
pub const MAX_TAG_CHARS: usize = 255;
/// Group types Oxtrail stores have indexes 0 to this.
pub const MAX_GROUP_TYPE_INDEX: i64 = 4;

const OPERATORS: [&str; 33] = [
    "exact",
    "is_not",
    "icontains",
    "not_icontains",
    "icontains_multi",
    "not_icontains_multi",
    "regex",
    "not_regex",
    "gt",
    "gte",
    "lt",
    "lte",
    "is_set",
    "is_not_set",
    "is_date_exact",
    "is_date_after",
    "is_date_before",
    "in",
    "not_in",
    "flag_evaluates_to",
    "starts_with",
    "not_starts_with",
    "ends_with",
    "not_ends_with",
    "semver_eq",
    "semver_neq",
    "semver_gt",
    "semver_gte",
    "semver_lt",
    "semver_lte",
    "semver_tilde",
    "semver_caret",
    "semver_wildcard",
];
const PROPERTY_TYPES: [&str; 4] = ["person", "cohort", "group", "flag"];
const RESERVED_NEW_VARIANT_KEYS: [&str; 4] = ["null", "", "true", "false"];
const VARIANT_SENTINELS: [&str; 2] = ["$false", "$true"];
const I32: (i64, i64) = (i32::MIN as i64, i32::MAX as i64);
const I64: (i64, i64) = (i64::MIN, i64::MAX);

/// A refused write: PostHog's validation error on `attr` with its `code`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Invalid {
    pub attr: Option<String>,
    pub code: String,
    pub detail: String,
}

impl Invalid {
    pub fn new(attr: Option<&str>, code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            attr: attr.map(str::to_owned),
            code: code.into(),
            detail: detail.into(),
        }
    }

    fn filters(code: impl Into<String>, detail: impl Into<String>) -> Self {
        Self::new(Some("filters"), code, detail)
    }

    /// One of Oxtrail's bounds, on `filters`.
    fn bound(detail: impl Into<String>) -> Self {
        Self::filters("invalid_input", detail)
    }
}

/// Which checks a write of `filters` gets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Rules {
    /// Every rule, as the API checks a write.
    All,
    /// The shape, the bounds and dependencies, without the cross-field rules (internal writers, such as surveys).
    Shape,
}

/// Another live flag of the project, as the dependency checks see it.
#[derive(Debug, Clone)]
pub struct Known {
    pub key: String,
    pub active: bool,
    pub dependencies: Vec<i64>,
}

/// What a write of `filters` is checked against.
pub struct Write<'a> {
    /// The flag being changed; `None` on create.
    pub id: Option<i64>,
    pub key: &'a str,
    /// The stored `filters` of the flag being changed.
    pub stored: Option<&'a Map<String, Value>>,
    /// The project's live flags but this one.
    pub others: &'a HashMap<i64, Known>,
    pub rules: Rules,
}

/// The `filters` a write stores: `raw` merged over the stored ones at the top level, checked and normalised.
pub fn filters(raw: &Value, write: &Write) -> Result<Map<String, Value>, Invalid> {
    let Some(raw) = raw.as_object() else {
        return Err(Invalid::filters(
            "invalid",
            format!("Filters must be a dictionary, got {}", type_name(raw)),
        ));
    };
    if raw.contains_key("version") {
        return Err(Invalid::filters(
            "reserved_config_version",
            "filters.version is reserved. Remove it from the request.",
        ));
    }
    let held: HashSet<&str> = write
        .stored
        .map(|stored| variant_keys(stored).collect())
        .unwrap_or_default();
    if let Some(key) = variant_keys(raw).find(|key| {
        VARIANT_SENTINELS.contains(key)
            || (RESERVED_NEW_VARIANT_KEYS.contains(key) && !held.contains(key))
    }) {
        let detail = if key.is_empty() {
            "Variant keys can't be empty. Enter a key for each variant.".to_owned()
        } else {
            format!("The variant key \"{key}\" is reserved. Choose another key.")
        };
        return Err(Invalid::filters("reserved_variant_key", detail));
    }
    if let Some(stored) = write.stored
        && raw.is_empty()
    {
        return Ok(stored.clone());
    }
    let mut merged = write.stored.cloned().unwrap_or_default();
    merged.extend(raw.iter().map(|(key, value)| (key.clone(), value.clone())));
    within_size(&merged)?;
    let mut merged = shape(&merged).map_err(Violation::invalid)?;
    let groups = merged["groups"].as_array().map_or(0, Vec::len);
    if write.id.is_none() && groups == 0 {
        return Err(Invalid::filters(
            "invalid_input",
            "Feature flags must have at least one condition set (group).",
        ));
    }
    normalise_aggregation(&mut merged);
    oxtrail_rules(&merged)?;
    dependencies(&merged, write)?;
    if write.rules == Rules::All
        && let Some(violation) = cross_field(&merged).into_iter().next()
    {
        return Err(Invalid::filters(
            violation.rule,
            format!("{}: {}", violation.path, violation.message),
        ));
    }
    regexes(&merged, write.stored)?;
    within_size(&merged)?;
    Ok(merged)
}

/// The compact JSON size PostHog compares with its bound, keys sorted.
pub fn size(filters: &Map<String, Value>) -> usize {
    serde_json::to_string(filters).map_or(0, |text| text.len())
}

fn within_size(filters: &Map<String, Value>) -> Result<(), Invalid> {
    let size = size(filters);
    if size > MAX_FILTERS_BYTES {
        return Err(Invalid::filters(
            "invalid_input",
            format!(
                "Feature flag filters exceed maximum size of {MAX_FILTERS_BYTES} bytes. Current size: {size} bytes. \
                 Please simplify conditions or reduce payload sizes."
            ),
        ));
    }
    Ok(())
}

/// Each string variant key of `filters`.
pub fn variant_keys(filters: &Map<String, Value>) -> impl Iterator<Item = &str> {
    filters
        .get("multivariate")
        .and_then(|multivariate| multivariate.get("variants"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(|variant| variant.get("key")?.as_str())
}

/// A flag key: PostHog's charset, and at most [`MAX_KEY_CHARS`].
pub fn key(key: &str) -> Result<(), Invalid> {
    let valid = !key.is_empty()
        && key
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_');
    if !valid {
        return Err(Invalid::new(
            Some("key"),
            "invalid_key",
            "Only letters, numbers, hyphens (-) & underscores (_) are allowed.",
        ));
    }
    let chars = key.chars().count();
    if chars > MAX_KEY_CHARS {
        return Err(Invalid::new(
            Some("key"),
            "max_length",
            format!("The key has {chars} characters; a key can have at most {MAX_KEY_CHARS}."),
        ));
    }
    Ok(())
}

pub fn name(name: &str) -> Result<(), Invalid> {
    let chars = name.chars().count();
    if chars > MAX_NAME_CHARS {
        return Err(Invalid::new(
            Some("name"),
            "max_length",
            format!("The name has {chars} characters; a name can have at most {MAX_NAME_CHARS}."),
        ));
    }
    Ok(())
}

/// `tags` or `evaluation_contexts`: a list of names, trimmed and lowercased as PostHog's `tagify` does them.
pub fn names(attr: &str, value: &Value, at_most: usize) -> Result<Vec<String>, Invalid> {
    let invalid = |detail: String| Invalid::new(Some(attr), "invalid_input", detail);
    let Some(items) = value.as_array() else {
        return Err(invalid(format!(
            "Expected a list of items but got type \"{}\".",
            type_name(value)
        )));
    };
    if items.len() > at_most {
        return Err(invalid(format!(
            "`{attr}` has {} items; a flag can have at most {at_most}.",
            items.len()
        )));
    }
    let mut names: Vec<String> = Vec::with_capacity(items.len());
    for item in items {
        let Some(text) = item.as_str() else {
            return Err(invalid("Not a valid string.".to_owned()));
        };
        let text = text.trim().to_lowercase();
        let chars = text.chars().count();
        if chars > MAX_TAG_CHARS {
            return Err(invalid(format!(
                "A name in `{attr}` has {chars} characters; it can have at most {MAX_TAG_CHARS}."
            )));
        }
        if !text.is_empty() && !names.contains(&text) {
            names.push(text);
        }
    }
    Ok(names)
}

/// One structural or cross-field violation: PostHog's rule id, the path with its indexes, the message.
#[derive(Debug, Clone, PartialEq, Eq)]
struct Violation {
    rule: String,
    path: String,
    message: String,
}

impl Violation {
    fn structural(path: &str, code: &str, message: impl Into<String>) -> Self {
        let mut stripped = String::with_capacity(path.len());
        let mut in_index = false;
        for character in path.chars() {
            match character {
                '[' => {
                    in_index = true;
                    stripped.push_str("[]");
                }
                ']' => in_index = false,
                _ if in_index => {}
                _ => stripped.push(character),
            }
        }
        let rule_path = if stripped.is_empty() {
            "filters".to_owned()
        } else {
            stripped
        };
        Self {
            rule: format!("structural.{rule_path}.{code}"),
            path: if path.is_empty() {
                "filters".to_owned()
            } else {
                path.to_owned()
            },
            message: message.into(),
        }
    }

    fn cross(rule: &str, path: String, message: String) -> Self {
        Self {
            rule: format!("cross_field.{rule}"),
            path,
            message,
        }
    }

    fn invalid(self) -> Invalid {
        Invalid::filters(self.rule, format!("{}: {}", self.path, self.message))
    }
}

type Shape<T> = Result<T, Violation>;

/// Python's name for the type of a JSON value, as PostHog's messages print it.
fn type_name(value: &Value) -> &'static str {
    match value {
        Value::Null => "NoneType",
        Value::Bool(_) => "bool",
        Value::Number(number) if number.is_f64() => "float",
        Value::Number(_) => "int",
        Value::String(_) => "str",
        Value::Array(_) => "list",
        Value::Object(_) => "dict",
    }
}

fn join(parent: &str, field: &str) -> String {
    if parent.is_empty() {
        field.to_owned()
    } else {
        format!("{parent}.{field}")
    }
}

/// A declared field of a serializer: required or not, nullable or not.
struct Field<'a> {
    name: &'static str,
    required: bool,
    nullable: bool,
    check: &'a dyn Fn(&Value, &str) -> Shape<Value>,
}

fn field<'a>(name: &'static str, check: &'a dyn Fn(&Value, &str) -> Shape<Value>) -> Field<'a> {
    Field {
        name,
        required: false,
        nullable: true,
        check,
    }
}

impl Field<'_> {
    fn required(mut self) -> Self {
        self.required = true;
        self
    }

    fn not_null(mut self) -> Self {
        self.nullable = false;
        self
    }
}

/// A DRF serializer of `fields` over `value`: unknown keys dropped, the first error in field order.
fn object(value: &Value, path: &str, fields: &[Field]) -> Shape<Map<String, Value>> {
    let Some(input) = value.as_object() else {
        return Err(Violation::structural(
            path,
            "invalid",
            format!(
                "Invalid data. Expected a dictionary, but got {}.",
                type_name(value)
            ),
        ));
    };
    let mut out = Map::new();
    for field in fields {
        let field_path = join(path, field.name);
        match input.get(field.name) {
            None if field.required => {
                return Err(Violation::structural(
                    &field_path,
                    "required",
                    "This field is required.",
                ));
            }
            None => {}
            Some(Value::Null) if field.nullable => {
                out.insert(field.name.to_owned(), Value::Null);
            }
            Some(Value::Null) => {
                return Err(Violation::structural(
                    &field_path,
                    "null",
                    "This field may not be null.",
                ));
            }
            Some(value) => {
                out.insert(field.name.to_owned(), (field.check)(value, &field_path)?);
            }
        }
    }
    Ok(out)
}

fn list(
    value: &Value,
    path: &str,
    allow_empty: bool,
    item: &dyn Fn(&Value, &str) -> Shape<Value>,
) -> Shape<Value> {
    let Some(items) = value.as_array() else {
        return Err(Violation::structural(
            path,
            "not_a_list",
            format!(
                "Expected a list of items but got type \"{}\".",
                type_name(value)
            ),
        ));
    };
    if items.is_empty() && !allow_empty {
        return Err(Violation::structural(
            path,
            "empty",
            "This list may not be empty.",
        ));
    }
    let mut out = Vec::with_capacity(items.len());
    for (index, value) in items.iter().enumerate() {
        out.push(item(value, &format!("{path}[{index}]"))?);
    }
    Ok(Value::Array(out))
}

fn string(value: &Value, path: &str, allow_blank: bool, max_chars: Option<usize>) -> Shape<Value> {
    let Some(text) = value.as_str() else {
        return Err(Violation::structural(
            path,
            "invalid",
            "Not a valid string.",
        ));
    };
    if text.is_empty() && !allow_blank {
        return Err(Violation::structural(
            path,
            "blank",
            "This field may not be blank.",
        ));
    }
    if let Some(max) = max_chars
        && text.chars().count() > max
    {
        return Err(Violation::structural(
            path,
            "max_length",
            format!("Ensure this field has no more than {max} characters."),
        ));
    }
    Ok(value.clone())
}

fn any_string(value: &Value, path: &str) -> Shape<Value> {
    string(value, path, true, None)
}

fn integer(value: &Value, path: &str, (min, max): (i64, i64)) -> Shape<Value> {
    let Some(number) = value.as_i64() else {
        let message = "A valid integer is required.";
        return match value.as_u64() {
            Some(_) => Err(Violation::structural(
                path,
                "max_value",
                format!("Ensure this value is less than or equal to {max}."),
            )),
            None => Err(Violation::structural(path, "invalid", message)),
        };
    };
    if number < min {
        return Err(Violation::structural(
            path,
            "min_value",
            format!("Ensure this value is greater than or equal to {min}."),
        ));
    }
    if number > max {
        return Err(Violation::structural(
            path,
            "max_value",
            format!("Ensure this value is less than or equal to {max}."),
        ));
    }
    Ok(value.clone())
}

fn int32(value: &Value, path: &str) -> Shape<Value> {
    integer(value, path, I32)
}

fn int64(value: &Value, path: &str) -> Shape<Value> {
    integer(value, path, I64)
}

fn boolean(value: &Value, path: &str) -> Shape<Value> {
    match value {
        Value::Bool(_) => Ok(value.clone()),
        _ => Err(Violation::structural(
            path,
            "invalid",
            "Must be a valid boolean.",
        )),
    }
}

fn anything(value: &Value, _: &str) -> Shape<Value> {
    Ok(value.clone())
}

/// A finite number from 0 to 100; whole numbers stay integers, as .NET and Java SDKs type them.
fn percentage(value: &Value, path: &str) -> Shape<Value> {
    let Some(number) = value.as_f64().filter(|_| value.is_number()) else {
        return Err(Violation::structural(
            path,
            "invalid",
            "A valid number is required.",
        ));
    };
    if number < 0.0 {
        return Err(Violation::structural(
            path,
            "min_value",
            "Ensure this value is greater than or equal to 0.",
        ));
    }
    if number > 100.0 {
        return Err(Violation::structural(
            path,
            "max_value",
            "Ensure this value is less than or equal to 100.",
        ));
    }
    Ok(if number.fract() == 0.0 {
        Value::from(number as i64)
    } else {
        value.clone()
    })
}

fn choice(value: &Value, path: &str, choices: &[&str]) -> Shape<Value> {
    if let Some(text) = value.as_str()
        && choices.contains(&text)
    {
        return Ok(value.clone());
    }
    let shown = match value {
        Value::String(text) => text.clone(),
        Value::Bool(true) => "True".to_owned(),
        Value::Bool(false) => "False".to_owned(),
        other => other.to_string(),
    };
    Err(Violation::structural(
        path,
        "invalid_choice",
        format!("\"{shown}\" is not a valid choice."),
    ))
}

/// A property key: a string, or a number made a string as PostHog stores flag ids.
fn property_key(value: &Value, path: &str) -> Shape<Value> {
    let text = match value {
        Value::Number(number) => number.to_string(),
        Value::String(text) => text.clone(),
        _ => {
            return Err(Violation::structural(
                path,
                "invalid",
                "Not a valid string.",
            ));
        }
    };
    string(&Value::String(text), path, false, None)
}

fn operator(value: &Value, path: &str) -> Shape<Value> {
    let canonical = match value.as_str() {
        Some("min") => Value::from("gte"),
        Some("max") => Value::from("lte"),
        _ => value.clone(),
    };
    choice(&canonical, path, &OPERATORS)
}

/// Any JSON value becomes its JSON text; a string must already be JSON text.
fn payloads(value: &Value, path: &str) -> Shape<Value> {
    let Some(input) = value.as_object() else {
        return Err(Violation::structural(
            path,
            "not_a_dict",
            format!(
                "Expected a dictionary of items but got type \"{}\".",
                type_name(value)
            ),
        ));
    };
    let mut out = Map::new();
    for (key, value) in input {
        let text = match value {
            Value::String(text) => {
                if serde_json::from_str::<Value>(text).is_err() {
                    let strict = ["NaN", "Infinity"].iter().any(|token| text.contains(token));
                    let message = if strict {
                        format!(
                            "Payload for key '{key}' is not valid strict JSON (NaN/Infinity not allowed)."
                        )
                    } else {
                        format!("Payload for key '{key}' is not valid JSON.")
                    };
                    return Err(Violation::structural(path, "invalid_payload_json", message));
                }
                text.clone()
            }
            other => other.to_string(),
        };
        out.insert(key.clone(), Value::String(text));
    }
    Ok(Value::Object(out))
}

fn property(value: &Value, path: &str) -> Shape<Value> {
    let kind = |value: &Value, path: &str| choice(value, path, &PROPERTY_TYPES);
    object(
        value,
        path,
        &[
            field("key", &property_key).required().not_null(),
            field("value", &anything),
            field("type", &kind).required().not_null(),
            field("operator", &operator),
            field("group_type_index", &int32),
            field("negation", &boolean),
            field("cohort_name", &any_string),
            field("group_key_names", &anything),
            field("label", &any_string),
        ],
    )
    .map(Value::Object)
}

fn condition(value: &Value, path: &str) -> Shape<Value> {
    let properties = |value: &Value, path: &str| list(value, path, true, &property);
    let mut condition = object(
        value,
        path,
        &[
            field("properties", &properties),
            field("rollout_percentage", &percentage),
            field("variant", &any_string),
            field("aggregation_group_type_index", &int32),
            field("description", &any_string),
            field("sort_key", &anything),
            field("exposure_frozen", &boolean),
            field("exposure_frozen_cohort", &int64),
        ],
    )?;
    if condition.get("properties").is_none_or(Value::is_null) {
        condition.insert("properties".to_owned(), Value::Array(Vec::new()));
    }
    Ok(Value::Object(condition))
}

fn variant(value: &Value, path: &str) -> Shape<Value> {
    let key = |value: &Value, path: &str| string(value, path, false, Some(MAX_KEY_CHARS));
    object(
        value,
        path,
        &[
            field("key", &key).required().not_null(),
            field("name", &any_string),
            field("rollout_percentage", &percentage)
                .required()
                .not_null(),
            field("description", &any_string),
        ],
    )
    .map(Value::Object)
}

fn multivariate(value: &Value, path: &str) -> Shape<Value> {
    let variants = |value: &Value, path: &str| list(value, path, false, &variant);
    object(
        value,
        path,
        &[field("variants", &variants).required().not_null()],
    )
    .map(Value::Object)
}

fn holdout(value: &Value, path: &str) -> Shape<Value> {
    object(
        value,
        path,
        &[
            field("id", &int64).required().not_null(),
            field("exclusion_percentage", &percentage)
                .required()
                .not_null(),
        ],
    )
    .map(Value::Object)
}

/// PostHog's structural tier: the shape serde can read, unknown keys dropped, aliases and payloads normalised.
fn shape(filters: &Map<String, Value>) -> Shape<Map<String, Value>> {
    let groups = |value: &Value, path: &str| list(value, path, true, &condition);
    let mut out = object(
        &Value::Object(filters.clone()),
        "",
        &[
            field("groups", &groups).not_null(),
            field("multivariate", &multivariate),
            field("aggregation_group_type_index", &int32),
            field("payloads", &payloads),
            field("feature_enrollment", &boolean),
            field("holdout", &holdout),
            field("early_exit", &boolean),
        ],
    )?;
    out.entry("groups")
        .or_insert_with(|| Value::Array(Vec::new()));
    Ok(out)
}

/// Each condition gets an explicit aggregation, which its group filters without an index take;
/// the flag's is their common one, else persons.
fn normalise_aggregation(filters: &mut Map<String, Value>) {
    let flag_level = filters
        .get("aggregation_group_type_index")
        .cloned()
        .unwrap_or(Value::Null);
    let Some(groups) = filters.get_mut("groups").and_then(Value::as_array_mut) else {
        return;
    };
    let mut aggregations = Vec::with_capacity(groups.len());
    for condition in groups.iter_mut().filter_map(Value::as_object_mut) {
        let aggregation = condition
            .entry("aggregation_group_type_index")
            .or_insert_with(|| flag_level.clone())
            .clone();
        if !aggregation.is_null()
            && let Some(properties) = condition
                .get_mut("properties")
                .and_then(Value::as_array_mut)
        {
            for property in properties.iter_mut().filter_map(Value::as_object_mut) {
                if property.get("type").and_then(Value::as_str) == Some("group")
                    && property.get("group_type_index").is_none_or(Value::is_null)
                {
                    property.insert("group_type_index".to_owned(), aggregation.clone());
                }
            }
        }
        aggregations.push(aggregation);
    }
    if let Some(first) = aggregations.first() {
        let common = if aggregations.iter().all(|aggregation| aggregation == first) {
            first.clone()
        } else {
            Value::Null
        };
        filters.insert("aggregation_group_type_index".to_owned(), common);
    }
}

fn conditions(filters: &Map<String, Value>) -> impl Iterator<Item = (usize, &Map<String, Value>)> {
    filters
        .get("groups")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, condition)| Some((index, condition.as_object()?)))
}

fn properties(
    condition: &Map<String, Value>,
) -> impl Iterator<Item = (usize, &Map<String, Value>)> {
    condition
        .get("properties")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .enumerate()
        .filter_map(|(index, property)| Some((index, property.as_object()?)))
}

fn group_index_in_range(value: Option<&Value>, path: String) -> Result<(), Invalid> {
    match value.and_then(Value::as_i64) {
        Some(index) if !(0..=MAX_GROUP_TYPE_INDEX).contains(&index) => Err(Invalid::filters(
            "invalid_input",
            format!("{path}: A group type index is 0 to {MAX_GROUP_TYPE_INDEX}; got {index}."),
        )),
        _ => Ok(()),
    }
}

/// What Oxtrail refuses beyond PostHog: its bounds, cohorts and holdouts, group types past 4.
fn oxtrail_rules(filters: &Map<String, Value>) -> Result<(), Invalid> {
    if filters
        .get("holdout")
        .is_some_and(|holdout| !holdout.is_null())
    {
        return Err(Invalid::filters(
            "invalid_input",
            "holdout: Oxtrail doesn't support holdouts yet; they come with experiments.",
        ));
    }
    let count = conditions(filters).count();
    if count > MAX_CONDITIONS {
        return Err(Invalid::bound(format!(
            "groups: The flag has {count} release conditions; a flag can have at most {MAX_CONDITIONS}."
        )));
    }
    for (index, condition) in conditions(filters) {
        group_index_in_range(
            condition.get("aggregation_group_type_index"),
            format!("groups[{index}].aggregation_group_type_index"),
        )?;
        let count = properties(condition).count();
        if count > MAX_PROPERTIES {
            return Err(Invalid::bound(format!(
                "groups[{index}].properties: The condition has {count} property filters; a condition can have at \
                 most {MAX_PROPERTIES}."
            )));
        }
        for (position, property) in properties(condition) {
            let path = format!("groups[{index}].properties[{position}]");
            if property.get("type").and_then(Value::as_str) == Some("cohort") {
                return Err(Invalid::new(
                    Some(&path),
                    "invalid_input",
                    "Oxtrail doesn't support cohorts yet.",
                ));
            }
            group_index_in_range(
                property.get("group_type_index"),
                format!("{path}.group_type_index"),
            )?;
            if let Some(values) = property.get("value").and_then(Value::as_array)
                && values.len() > MAX_VALUES
            {
                return Err(Invalid::bound(format!(
                    "{path}.value: The filter has {} values; a filter can have at most {MAX_VALUES}.",
                    values.len()
                )));
            }
        }
    }
    group_index_in_range(
        filters.get("aggregation_group_type_index"),
        "aggregation_group_type_index".to_owned(),
    )?;
    let variants = variant_keys(filters).count();
    if variants > MAX_VARIANTS {
        return Err(Invalid::bound(format!(
            "multivariate.variants: The flag has {variants} variants; a flag can have at most {MAX_VARIANTS}."
        )));
    }
    for (key, payload) in filters
        .get("payloads")
        .and_then(Value::as_object)
        .into_iter()
        .flatten()
    {
        let bytes = payload.as_str().map_or(0, str::len);
        if bytes > MAX_PAYLOAD_BYTES {
            return Err(Invalid::bound(format!(
                "payloads.{key}: The payload is {bytes} bytes; a payload can be at most {MAX_PAYLOAD_BYTES}."
            )));
        }
    }
    Ok(())
}

/// The flag ids `filters` depends on, as written: ids, or the text of what is not one.
fn references(filters: &Map<String, Value>) -> Vec<Result<i64, String>> {
    let mut found = Vec::new();
    for (_, condition) in conditions(filters) {
        for (_, property) in properties(condition) {
            if property.get("type").and_then(Value::as_str) != Some("flag") {
                continue;
            }
            let Some(key) = property
                .get("key")
                .and_then(Value::as_str)
                .filter(|key| !key.is_empty())
            else {
                continue;
            };
            let reference = key.trim().parse::<i64>().map_err(|_| key.to_owned());
            if !found.contains(&reference) {
                found.push(reference);
            }
        }
    }
    found
}

/// The flag ids a stored `filters` depends on.
pub fn dependency_ids(filters: &Map<String, Value>) -> Vec<i64> {
    references(filters)
        .into_iter()
        .filter_map(Result::ok)
        .collect()
}

/// Flag references name live, active flags of the project, by id; no flag depends on itself, no cycle, no
/// chain deeper than [`MAX_DEPENDENCY_DEPTH`].
fn dependencies(filters: &Map<String, Value>, write: &Write) -> Result<(), Invalid> {
    let mut ids = Vec::new();
    for reference in references(filters) {
        let id = reference.map_err(|reference| {
            Invalid::filters(
                "invalid",
                format!(
                    "Flag dependencies must reference flag IDs (integers), not flag keys. Invalid reference: \
                     '{reference}'"
                ),
            )
        })?;
        if Some(id) == write.id {
            return Err(Invalid::filters(
                "invalid",
                format!("Feature flag '{}' cannot depend on itself", write.key),
            ));
        }
        let Some(known) = write.others.get(&id) else {
            return Err(Invalid::filters(
                "invalid",
                format!("Flag dependency references non-existent flag with ID {id}"),
            ));
        };
        if !known.active {
            return Err(Invalid::filters(
                "invalid",
                format!(
                    "Cannot create dependency on disabled flag '{}' (ID: {id}). Flag dependencies must reference \
                     active flags only.",
                    known.key
                ),
            ));
        }
        ids.push(id);
    }
    if ids.is_empty() {
        return Ok(());
    }
    let this = write.id.unwrap_or(i64::MIN);
    let edges = |id: i64| -> &[i64] {
        if id == this {
            &ids
        } else {
            write
                .others
                .get(&id)
                .map_or(&[], |known| known.dependencies.as_slice())
        }
    };
    let key_of = |id: i64| {
        if id == this {
            write.key.to_owned()
        } else {
            write
                .others
                .get(&id)
                .map_or_else(|| id.to_string(), |known| known.key.clone())
        }
    };
    if let Some(cycle) = cycle_through(this, &edges) {
        let path: Vec<String> = cycle.into_iter().map(key_of).collect();
        return Err(Invalid::filters(
            "invalid",
            format!("Circular dependency detected: {}", path.join(" → ")),
        ));
    }
    let depth = deepest_chain(this, write.others.keys().copied(), &edges);
    if depth > MAX_DEPENDENCY_DEPTH {
        return Err(Invalid::bound(format!(
            "The longest chain of flag dependencies would have {depth} steps; it can have at most {MAX_DEPENDENCY_DEPTH}."
        )));
    }
    Ok(())
}

/// A path from `start` back to itself, if one exists, as the flags along it.
fn cycle_through<'e>(start: i64, edges: &dyn Fn(i64) -> &'e [i64]) -> Option<Vec<i64>> {
    let mut stack: Vec<(i64, usize)> = vec![(start, 0)];
    let mut seen: HashSet<i64> = HashSet::from([start]);
    while let Some((node, next)) = stack.last_mut() {
        let Some(&child) = edges(*node).get(*next) else {
            stack.pop();
            continue;
        };
        *next += 1;
        if child == start {
            let mut path: Vec<i64> = stack.iter().map(|(node, _)| *node).collect();
            path.push(start);
            return Some(path);
        }
        if seen.insert(child) {
            stack.push((child, 0));
        }
    }
    None
}

/// The most dependency steps in a chain through any flag, cycles having been refused.
fn deepest_chain<'e>(
    this: i64,
    others: impl Iterator<Item = i64>,
    edges: &dyn Fn(i64) -> &'e [i64],
) -> usize {
    let mut depth: HashMap<i64, usize> = HashMap::new();
    let mut deepest = 0;
    for root in std::iter::once(this).chain(others) {
        let mut stack: Vec<(i64, usize)> = vec![(root, 0)];
        while let Some((node, next)) = stack.last_mut() {
            if depth.contains_key(node) {
                stack.pop();
                continue;
            }
            match edges(*node).get(*next).copied() {
                Some(child) => {
                    *next += 1;
                    if !depth.contains_key(&child) && !stack.iter().any(|(open, _)| *open == child)
                    {
                        stack.push((child, 0));
                    }
                }
                None => {
                    let node = *node;
                    let own = edges(node)
                        .iter()
                        .filter_map(|child| depth.get(child))
                        .map(|depth| depth + 1)
                        .max()
                        .unwrap_or(0);
                    deepest = deepest.max(own);
                    depth.insert(node, own);
                    stack.pop();
                }
            }
        }
    }
    deepest
}

const DATE_OPERATORS: [&str; 3] = ["is_date_exact", "is_date_after", "is_date_before"];
const STRING_OPERATORS: [&str; 8] = [
    "regex",
    "not_regex",
    "icontains",
    "not_icontains",
    "starts_with",
    "not_starts_with",
    "ends_with",
    "not_ends_with",
];
const NUMBER_OPERATORS: [&str; 4] = ["gt", "gte", "lt", "lte"];
const LIST_OPERATORS: [&str; 2] = ["icontains_multi", "not_icontains_multi"];
const COHORT_OPERATORS: [&str; 2] = ["in", "not_in"];

/// PostHog's cross-field rules, every one, in its order.
fn cross_field(filters: &Map<String, Value>) -> Vec<Violation> {
    let mut found = Vec::new();
    let variants: Vec<&Map<String, Value>> = filters
        .get("multivariate")
        .and_then(|multivariate| multivariate.get("variants"))
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter_map(Value::as_object)
        .collect();
    let keys: Vec<&str> = variants
        .iter()
        .filter_map(|variant| variant.get("key")?.as_str())
        .collect();
    if !variants.is_empty() {
        let sum: f64 = variants
            .iter()
            .filter_map(|variant| variant.get("rollout_percentage")?.as_f64())
            .sum();
        if (sum - 100.0).abs() > 1e-9 {
            let shown = if sum.fract() == 0.0 {
                format!("{}", sum as i64)
            } else {
                format!("{sum}")
            };
            found.push(Violation::cross(
                "variant_rollout_sum_not_100",
                "multivariate.variants".to_owned(),
                format!("Variant rollout percentages must sum to 100, got {shown}."),
            ));
        }
        let mut seen = HashSet::new();
        let mut duplicated: Vec<&str> = keys
            .iter()
            .copied()
            .filter(|key| !seen.insert(*key))
            .collect();
        duplicated.sort_unstable();
        duplicated.dedup();
        if !duplicated.is_empty() {
            found.push(Violation::cross(
                "variant_keys_not_unique",
                "multivariate.variants".to_owned(),
                format!(
                    "Variant keys must be unique, duplicated: {}.",
                    duplicated.join(", ")
                ),
            ));
        }
    }
    let multivariate = filters
        .get("multivariate")
        .is_some_and(|value| !value.is_null());
    for key in filters
        .get("payloads")
        .and_then(Value::as_object)
        .into_iter()
        .flat_map(Map::keys)
    {
        if multivariate && !keys.contains(&key.as_str()) {
            found.push(Violation::cross(
                "payload_key_not_a_variant",
                format!("payloads.{key}"),
                format!("Payload key '{key}' does not match any variant key."),
            ));
        } else if !multivariate && key != "true" {
            found.push(Violation::cross(
                "payload_key_not_true",
                format!("payloads.{key}"),
                format!(
                    "Payload key '{key}' is invalid: boolean flags only support the 'true' key."
                ),
            ));
        }
    }
    for (index, condition) in conditions(filters) {
        if let Some(variant) = condition.get("variant").and_then(Value::as_str)
            && !variant.is_empty()
            && !keys.contains(&variant)
        {
            found.push(Violation::cross(
                "group_variant_not_a_variant",
                format!("groups[{index}].variant"),
                format!("Variant override '{variant}' does not match any variant key."),
            ));
        }
    }
    let flag_level = filters
        .get("aggregation_group_type_index")
        .cloned()
        .unwrap_or(Value::Null);
    for (index, condition) in conditions(filters) {
        let aggregation = condition
            .get("aggregation_group_type_index")
            .unwrap_or(&flag_level);
        for (position, property) in properties(condition) {
            let path = format!("groups[{index}].properties[{position}]");
            let kind = property.get("type").and_then(Value::as_str);
            if aggregation.is_null() {
                if !matches!(kind, Some("person" | "cohort" | "flag")) {
                    found.push(Violation::cross(
                        "person_aggregation_property_type",
                        path,
                        "Person-aggregated conditions can only use person, cohort, and flag properties.".to_owned(),
                    ));
                }
            } else if kind != Some("group") {
                found.push(Violation::cross(
                    "group_aggregation_property_type",
                    path,
                    "Group-aggregated conditions can only use group properties.".to_owned(),
                ));
            } else if property.get("group_type_index").unwrap_or(&Value::Null) != aggregation {
                found.push(Violation::cross(
                    "group_property_type_index_mismatch",
                    path,
                    "Group properties must match the condition set's group type.".to_owned(),
                ));
            }
        }
    }
    for (index, condition) in conditions(filters) {
        for (position, property) in properties(condition) {
            operator_value(&mut found, index, position, property);
        }
    }
    found
}

fn operator_value(
    found: &mut Vec<Violation>,
    index: usize,
    position: usize,
    property: &Map<String, Value>,
) {
    let at = format!("groups[{index}].properties[{position}]");
    let operator = property.get("operator").and_then(Value::as_str);
    let kind = property.get("type").and_then(Value::as_str);
    let value = property.get("value").unwrap_or(&Value::Null);
    let shown = || match value {
        Value::String(text) => text.clone(),
        Value::Null => "None".to_owned(),
        other => other.to_string(),
    };
    if kind == Some("flag") && operator != Some("flag_evaluates_to") {
        found.push(Violation::cross(
            "flag_property_requires_flag_evaluates_to",
            format!("{at}.operator"),
            "Flag properties must use the 'flag_evaluates_to' operator.".to_owned(),
        ));
    }
    let Some(operator) = operator else { return };
    if COHORT_OPERATORS.contains(&operator) && kind != Some("cohort") {
        found.push(Violation::cross(
            "in_not_in_requires_cohort",
            format!("{at}.operator"),
            format!("Operator {operator} is only supported on cohort properties."),
        ));
    }
    if kind == Some("cohort") && !COHORT_OPERATORS.contains(&operator) {
        found.push(Violation::cross(
            "cohort_requires_in_or_not_in",
            format!("{at}.operator"),
            format!("Cohort properties must use the 'in' or 'not_in' operator, not '{operator}'."),
        ));
    }
    let path = format!("{at}.value");
    if DATE_OPERATORS.contains(&operator)
        && value
            .as_str()
            .and_then(|text| matching::parse_date(text, chrono::Utc::now()))
            .is_none()
    {
        found.push(Violation::cross(
            "date_value_not_parseable",
            path.clone(),
            format!("Invalid date value: {}.", shown()),
        ));
    }
    if STRING_OPERATORS.contains(&operator) && !value.is_string() {
        found.push(Violation::cross(
            "operator_requires_string_value",
            path.clone(),
            format!("Operator {operator} requires a string value."),
        ));
    }
    if NUMBER_OPERATORS.contains(&operator)
        && !(value.is_string() || value.as_f64().is_some_and(f64::is_finite))
    {
        found.push(Violation::cross(
            "operator_requires_string_value",
            path.clone(),
            format!("Operator {operator} requires a string or number value."),
        ));
    }
    if LIST_OPERATORS.contains(&operator) && !value.is_array() {
        found.push(Violation::cross(
            "operator_requires_list_value",
            path.clone(),
            format!("Operator {operator} requires a list of values."),
        ));
    }
    let semver = serde_json::from_value::<Operator>(Value::from(operator))
        .ok()
        .filter(|operator| {
            matches!(
                operator,
                Operator::SemverEq
                    | Operator::SemverNeq
                    | Operator::SemverGt
                    | Operator::SemverGte
                    | Operator::SemverLt
                    | Operator::SemverLte
                    | Operator::SemverTilde
                    | Operator::SemverCaret
                    | Operator::SemverWildcard
            )
        });
    if let Some(semver) = semver {
        if !value.is_string() {
            found.push(Violation::cross(
                "semver_value_invalid",
                path,
                format!("Invalid value for operator {operator}: expected a semver string."),
            ));
        } else if !matching::semver_filter_valid(semver, value) {
            found.push(Violation::cross(
                "semver_value_invalid",
                path,
                format!("Invalid semver value for operator {operator}: {}.", shown()),
            ));
        }
    }
}

/// Regex patterns compile under the evaluator's bounds and stay within Oxtrail's sizes; stored ones are kept.
fn regexes(
    filters: &Map<String, Value>,
    stored: Option<&Map<String, Value>>,
) -> Result<(), Invalid> {
    let stored_patterns: HashSet<&str> = stored
        .map(|stored| {
            conditions(stored)
                .flat_map(|(_, condition)| properties(condition))
                .filter(|(_, property)| is_regex(property))
                .filter_map(|(_, property)| property.get("value")?.as_str())
                .collect()
        })
        .unwrap_or_default();
    let mut total = 0;
    for (index, condition) in conditions(filters) {
        for (position, property) in properties(condition) {
            if !is_regex(property) {
                continue;
            }
            let path = format!("groups[{index}].properties[{position}].value");
            let pattern = property
                .get("value")
                .map(matching::text)
                .unwrap_or_default();
            if pattern.len() > MAX_REGEX_BYTES {
                return Err(Invalid::bound(format!(
                    "{path}: The regex is {} bytes; a regex can be at most {MAX_REGEX_BYTES}.",
                    pattern.len()
                )));
            }
            total += pattern.len();
            let stored = property
                .get("value")
                .and_then(Value::as_str)
                .is_some_and(|text| stored_patterns.contains(text));
            if !stored && matches!(CompiledRegex::new(&pattern), CompiledRegex::Invalid) {
                return Err(Invalid::filters(
                    "invalid",
                    format!("{path}: invalid regex pattern"),
                ));
            }
        }
    }
    if total > MAX_FLAG_REGEX_BYTES {
        return Err(Invalid::bound(format!(
            "The flag's regex patterns are {total} bytes in all; a flag can have at most {MAX_FLAG_REGEX_BYTES}."
        )));
    }
    Ok(())
}

fn is_regex(property: &Map<String, Value>) -> bool {
    matches!(
        property.get("operator").and_then(Value::as_str),
        Some("regex" | "not_regex")
    )
}

#[cfg(test)]
mod tests;
