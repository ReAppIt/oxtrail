//! Adapted from PostHog's survey serializers (`products/surveys/backend/api/survey.py`, MIT), see
//! THIRD_PARTY_NOTICES.md: what a request may set on a survey, with the stricter checks of docs/compat/surveys.md §3.

use std::sync::LazyLock;

use regex::Regex;
use serde_json::{Map, Value};

use super::html;

/// Characters of a survey's name, as PostHog's column.
pub const MAX_NAME: usize = 400;
/// Characters of a survey's description.
pub const MAX_DESCRIPTION: usize = 10_000;
/// Questions of a survey.
pub const MAX_QUESTIONS: usize = 50;
/// Choices of a question.
pub const MAX_CHOICES: usize = 100;
/// Characters of a question's or appearance's text, a choice, a link, a URL condition or a translation.
pub const MAX_TEXT: usize = 5_000;
/// Characters of a question id.
pub const MAX_QUESTION_ID: usize = 100;
/// Languages of a survey's or a question's translations.
pub const MAX_LANGUAGES: usize = 50;
/// Event names a survey's `conditions.events` may name, and device types its `deviceTypes`.
pub const MAX_CONDITION_VALUES: usize = 50;

pub const TYPES: [&str; 3] = ["popover", "widget", "api"];
const QUESTION_TYPES: [&str; 5] = ["open", "link", "rating", "single_choice", "multiple_choice"];
const MATCH_TYPES: [&str; 6] = [
    "regex",
    "not_regex",
    "exact",
    "is_not",
    "icontains",
    "not_icontains",
];
const POSITIONS: [&str; 10] = [
    "top_left",
    "top_center",
    "top_right",
    "middle_left",
    "middle_center",
    "middle_right",
    "left",
    "center",
    "right",
    "next_to_trigger",
];
const QUESTION_HTML: [&str; 5] = [
    "question",
    "description",
    "buttonText",
    "lowerBoundLabel",
    "upperBoundLabel",
];
const APPEARANCE_HTML: [&str; 7] = [
    "thankYouMessageHeader",
    "thankYouMessageDescription",
    "thankYouMessageCloseButtonText",
    "introScreenHeader",
    "introScreenDescription",
    "introScreenButtonText",
    "backButtonText",
];
/// Appearance texts older SDKs also put in a page as HTML, which translations don't carry.
const APPEARANCE_RENDERED: [&str; 2] = ["submitButtonText", "widgetLabel"];
/// Appearance fields, besides the colors, that the SDKs write into CSS as they are.
const APPEARANCE_CSS: [&str; 7] = [
    "fontFamily",
    "maxWidth",
    "zIndex",
    "boxPadding",
    "borderRadius",
    "boxShadow",
    "disabledButtonOpacity",
];
/// Characters of an appearance CSS value.
pub const MAX_CSS: usize = 200;
const RESERVED_LANGUAGES: [&str; 3] = ["default", "original", "base"];
pub const DEFAULT_LANGUAGE: &str = "en";

static BCP47: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"^[a-z]{2,3}(-[a-z0-9]{2,8}){0,3}$").expect("a valid pattern"));
static MAILTO: LazyLock<Regex> = LazyLock::new(|| {
    Regex::new(r"^mailto:[a-zA-Z0-9._%+-]+@[a-zA-Z0-9.-]+\.[a-zA-Z]{2,}$").expect("a valid pattern")
});

/// A 400: the field it's about, such as `questions.2` or `conditions.url`, and why.
#[derive(Debug, PartialEq)]
pub struct Refusal {
    pub attr: String,
    pub code: &'static str,
    pub detail: String,
}

impl Refusal {
    pub fn new(attr: impl Into<String>, detail: impl Into<String>) -> Self {
        Self {
            attr: attr.into(),
            code: "invalid_input",
            detail: detail.into(),
        }
    }

    /// The refusal of question `index`: its attr names it, and its text starts with "Question N".
    fn at_question(mut self, index: usize) -> Self {
        let number = format!("Question {}", index + 1);
        let named = self
            .detail
            .strip_prefix(&number)
            .is_some_and(|rest| rest.starts_with([':', ' ']));
        if !named {
            self.detail = format!("{number}: {}", self.detail);
        }
        self.attr = format!("questions.{index}");
        self
    }
}

/// The fields a request sets: `None` when not sent; the inner `None` when sent as `null`.
#[derive(Debug, Default)]
pub struct Fields {
    pub name: Option<String>,
    pub description: Option<String>,
    pub kind: Option<String>,
    pub questions: Option<Vec<Map<String, Value>>>,
    pub conditions: Option<Option<Map<String, Value>>>,
    pub appearance: Option<Option<Map<String, Value>>>,
    pub schedule: Option<Option<String>>,
    pub start_date_ms: Option<Option<i64>>,
    pub end_date_ms: Option<Option<i64>>,
    pub archived: Option<bool>,
    pub responses_limit: Option<Option<i64>>,
    pub enable_partial_responses: Option<Option<bool>>,
    pub translations: Option<Option<Map<String, Value>>>,
    pub base_language: Option<String>,
}

type Checked<T> = Result<T, Refusal>;

/// Reads `body`; `base` is the language the translations must differ from when the body doesn't set one.
pub fn read(body: &Map<String, Value>, creating: bool, base: &str) -> Checked<Fields> {
    refuse_unserved(body)?;
    let base_language = match body.get("base_language") {
        None => None,
        Some(value) => Some(base_language(value)?),
    };
    let base = base_language.as_deref().unwrap_or(base);
    let mut fields = Fields {
        base_language: base_language.clone(),
        ..Fields::default()
    };
    match body.get("name") {
        None if creating => return Err(Refusal::new("name", "This field is required.")),
        None => {}
        Some(value) => fields.name = Some(name(value)?),
    }
    if let Some(value) = body.get("description") {
        fields.description = Some(match value {
            Value::String(text) if text.chars().count() > MAX_DESCRIPTION => {
                return Err(Refusal::new(
                    "description",
                    format!(
                        "A description has at most {MAX_DESCRIPTION} characters; this one has {}.",
                        text.chars().count()
                    ),
                ));
            }
            Value::String(text) => text.clone(),
            Value::Null => return Err(Refusal::new("description", "This field may not be null.")),
            _ => return Err(Refusal::new("description", "Not a valid string.")),
        });
    }
    match body.get("type") {
        None if creating => return Err(Refusal::new("type", "This field is required.")),
        None => {}
        Some(value) => fields.kind = Some(kind(value)?),
    }
    if let Some(value) = body.get("questions") {
        fields.questions = Some(questions(value, base)?);
    }
    if let Some(value) = body.get("conditions") {
        fields.conditions = Some(conditions(value)?);
    }
    if let Some(value) = body.get("appearance") {
        fields.appearance = Some(appearance(value)?);
    }
    if let Some(value) = body.get("schedule") {
        fields.schedule = Some(match value {
            Value::Null => None,
            Value::String(schedule) if schedule == "once" || schedule == "always" => {
                Some(schedule.clone())
            }
            Value::String(schedule) if schedule == "recurring" => {
                return Err(Refusal::new(
                    "schedule",
                    "Oxtrail doesn't repeat surveys yet: schedule may be once or always.",
                ));
            }
            _ => {
                return Err(Refusal::new(
                    "schedule",
                    "Schedule must be one of: once, recurring, always",
                ));
            }
        });
    }
    for (key, slot) in [
        ("start_date", &mut fields.start_date_ms),
        ("end_date", &mut fields.end_date_ms),
    ] {
        if let Some(value) = body.get(key) {
            *slot = Some(date(key, value)?);
        }
    }
    if let Some(value) = body.get("archived") {
        fields.archived = Some(
            value
                .as_bool()
                .ok_or_else(|| Refusal::new("archived", "Must be a valid boolean."))?,
        );
    }
    if let Some(value) = body.get("responses_limit") {
        fields.responses_limit = Some(responses_limit(value)?);
    }
    if let Some(value) = body.get("enable_partial_responses") {
        fields.enable_partial_responses = Some(match value {
            Value::Null => None,
            Value::Bool(flag) => Some(*flag),
            _ => {
                return Err(Refusal::new(
                    "enable_partial_responses",
                    "Must be a valid boolean.",
                ));
            }
        });
    }
    if let Some(value) = body.get("translations") {
        fields.translations = Some(translations(value, base)?);
    }
    Ok(fields)
}

/// Fields that need what Oxtrail doesn't have: survey flags, insights, iterations, sampling, hosted pages.
fn refuse_unserved(body: &Map<String, Value>) -> Checked<()> {
    let set = |key: &str| {
        body.get(key).is_some_and(|value| {
            !matches!(value, Value::Null | Value::Bool(false)) && value != &Value::from(0)
        })
    };
    for (key, why) in [
        (
            "linked_flag_id",
            "Oxtrail doesn't link surveys to feature flags yet.",
        ),
        (
            "targeting_flag_id",
            "Oxtrail doesn't target surveys by feature flags yet.",
        ),
        (
            "targeting_flag_filters",
            "Oxtrail doesn't target surveys by person properties yet.",
        ),
        (
            "remove_targeting_flag",
            "Oxtrail doesn't give surveys targeting flags yet.",
        ),
        (
            "linked_insight_id",
            "Oxtrail doesn't link surveys to insights yet.",
        ),
        ("iteration_count", "Oxtrail doesn't repeat surveys yet."),
        (
            "iteration_frequency_days",
            "Oxtrail doesn't repeat surveys yet.",
        ),
        (
            "repeat_until_stopped",
            "Oxtrail doesn't repeat surveys yet.",
        ),
        (
            "response_sampling_start_date",
            "Oxtrail doesn't sample survey responses yet.",
        ),
        (
            "response_sampling_interval",
            "Oxtrail doesn't sample survey responses yet.",
        ),
        (
            "response_sampling_limit",
            "Oxtrail doesn't sample survey responses yet.",
        ),
        (
            "response_sampling_daily_limits",
            "Oxtrail doesn't sample survey responses yet.",
        ),
        (
            "enable_iframe_embedding",
            "Oxtrail doesn't serve hosted surveys yet.",
        ),
    ] {
        if set(key) {
            return Err(Refusal::new(key, why));
        }
    }
    Ok(())
}

fn name(value: &Value) -> Checked<String> {
    let Value::String(name) = value else {
        return Err(Refusal::new("name", "Not a valid string."));
    };
    let name = name.trim();
    if name.is_empty() {
        return Err(Refusal::new("name", "This field may not be blank."));
    }
    let length = name.chars().count();
    if length > MAX_NAME {
        return Err(Refusal::new(
            "name",
            format!("Ensure this field has no more than {MAX_NAME} characters; it has {length}."),
        ));
    }
    Ok(name.to_owned())
}

fn kind(value: &Value) -> Checked<String> {
    match value.as_str() {
        Some(kind) if TYPES.contains(&kind) => Ok(kind.to_owned()),
        Some("external_survey") => Err(Refusal::new(
            "type",
            "Oxtrail doesn't serve hosted surveys (external_survey) yet.",
        )),
        _ => Err(Refusal::new(
            "type",
            format!("{value} is not a valid choice: type must be popover, widget or api."),
        )),
    }
}

fn date(key: &'static str, value: &Value) -> Checked<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::String(text) => crate::intake::time::parse_lenient(text).map(Some).ok_or_else(|| {
            Refusal::new(
                key,
                "Datetime has wrong format. Use one of these formats instead: YYYY-MM-DDThh:mm[:ss[.uuuuuu]][+HH:MM|-HH:MM|Z].",
            )
        }),
        _ => Err(Refusal::new(key, "Datetime has wrong format.")),
    }
}

fn responses_limit(value: &Value) -> Checked<Option<i64>> {
    match value {
        Value::Null => Ok(None),
        Value::Number(number) => match number.as_i64() {
            Some(limit) if (1..=super::MAX_RESPONSES_LIMIT).contains(&limit) => Ok(Some(limit)),
            Some(limit) if limit > super::MAX_RESPONSES_LIMIT => Err(Refusal::new(
                "responses_limit",
                format!(
                    "responses_limit is at most {}; this one is {limit}.",
                    super::MAX_RESPONSES_LIMIT
                ),
            )),
            _ => Err(Refusal::new(
                "responses_limit",
                "responses_limit must be a whole number of at least 1.",
            )),
        },
        _ => Err(Refusal::new(
            "responses_limit",
            "A valid integer is required.",
        )),
    }
}

/// The text of `value` at `field`, checked for its bound and, for text rendered as HTML, its markup.
fn text(attr: impl Into<String>, at: &str, value: &Value, rendered: bool) -> Checked<String> {
    let attr = attr.into();
    let Value::String(text) = value else {
        return Err(Refusal::new(attr, format!("{at} must be a string")));
    };
    let length = text.chars().count();
    if length > MAX_TEXT {
        return Err(Refusal::new(
            attr,
            format!("{at} has at most {MAX_TEXT} characters; it has {length}."),
        ));
    }
    if rendered && let Some(why) = html::refused(text) {
        return Err(Refusal::new(attr, format!("{at}: {why}.")));
    }
    Ok(text.clone())
}

/// A truthy value, as Python reads one: not null, false, 0 or empty.
fn truthy(value: Option<&Value>) -> Option<&Value> {
    value.filter(|value| match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64() != Some(0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(items) => !items.is_empty(),
        Value::Object(object) => !object.is_empty(),
    })
}

fn questions(value: &Value, base: &str) -> Checked<Vec<Map<String, Value>>> {
    let Value::Array(items) = value else {
        return Err(Refusal::new(
            "questions",
            "Questions must be a list of objects",
        ));
    };
    if items.len() > MAX_QUESTIONS {
        return Err(Refusal::new(
            "questions",
            format!(
                "A survey has at most {MAX_QUESTIONS} questions; this one has {}.",
                items.len()
            ),
        ));
    }
    let mut cleaned = Vec::with_capacity(items.len());
    for (index, item) in items.iter().enumerate() {
        let Value::Object(question) = item else {
            return Err(
                Refusal::new("questions", "a question must be an object.").at_question(index)
            );
        };
        cleaned.push(
            self::question(question, index, items.len(), base)
                .map_err(|refusal| refusal.at_question(index))?,
        );
    }
    let mut ids = std::collections::HashMap::new();
    for (index, question) in cleaned.iter().enumerate() {
        if let Some(Value::String(id)) = question.get("id")
            && let Some(first) = ids.insert(id.as_str(), index)
        {
            return Err(Refusal::new(
                "questions",
                format!("its id {id} is question {}'s too.", first + 1),
            )
            .at_question(index));
        }
    }
    Ok(cleaned)
}

fn question(
    question: &Map<String, Value>,
    index: usize,
    count: usize,
    base: &str,
) -> Checked<Map<String, Value>> {
    let number = index + 1;
    let at = |field: &str| format!("Question {number}: {field}");
    let mut cleaned = question.clone();
    match question.get("question") {
        None | Some(Value::Null) => {
            return Err(Refusal::new("questions", "Question text is required"));
        }
        Some(Value::String(text)) if text.is_empty() => {
            return Err(Refusal::new("questions", "Question text is required"));
        }
        Some(Value::String(_)) => {}
        Some(_) => return Err(Refusal::new("questions", "Question text must be a string")),
    }
    for field in QUESTION_HTML {
        if let Some(value) = truthy(question.get(field)) {
            text("questions", &at(field), value, true)?;
        }
    }
    let kind = question
        .get("type")
        .and_then(Value::as_str)
        .unwrap_or_default();
    if !QUESTION_TYPES.contains(&kind) {
        return Err(Refusal::new(
            "questions",
            format!(
                "Question {number}: type must be one of open, link, rating, single_choice, multiple_choice."
            ),
        ));
    }
    match question.get("id") {
        None | Some(Value::Null) => {
            cleaned.remove("id");
        }
        Some(Value::String(id)) if id.is_empty() => {
            cleaned.remove("id");
        }
        Some(Value::String(id)) if id.chars().count() > MAX_QUESTION_ID => {
            return Err(Refusal::new(
                "questions",
                format!("{} has at most {MAX_QUESTION_ID} characters.", at("id")),
            ));
        }
        Some(Value::String(_)) => {}
        Some(_) => {
            return Err(Refusal::new(
                "questions",
                format!("{} must be a string", at("id")),
            ));
        }
    }
    let choices = match truthy(question.get("choices")) {
        None => None,
        Some(Value::Array(choices)) => Some(self::choices(choices, &at("choices"))?),
        Some(_) => {
            return Err(Refusal::new(
                "questions",
                "Question choices must be a list of strings",
            ));
        }
    };
    if matches!(kind, "single_choice" | "multiple_choice") && choices.is_none() {
        return Err(Refusal::new(
            "questions",
            format!("Question {number}: a {kind} question needs choices."),
        ));
    }
    if let Some(value) = truthy(question.get("descriptionContentType"))
        && !matches!(value.as_str(), Some("text" | "html"))
    {
        return Err(Refusal::new(
            "questions",
            "Question descriptionContentType must be one of ['text', 'html']",
        ));
    }
    for field in ["optional", "hasOpenChoice", "shuffleOptions"] {
        if let Some(value) = question.get(field)
            && !matches!(value, Value::Null | Value::Bool(_))
        {
            return Err(Refusal::new(
                "questions",
                format!("{} must be a boolean.", at(field)),
            ));
        }
    }
    if let Some(value) = truthy(question.get("link")) {
        let link = text("questions", &at("link"), value, false)?;
        self::link(&link, number)?;
    }
    if kind == "rating" {
        rating(question, number)?;
    }
    if let Some(rules) = question.get("validation").filter(|value| !value.is_null()) {
        validation(rules)?;
    }
    if let Some(branching) = question.get("branching").filter(|value| !value.is_null()) {
        self::branching(branching, count, number)?;
    }
    if let Some(translations) = question.get("translations") {
        let cleaned_translations =
            question_translations(translations, number, choices.as_ref(), base)?;
        cleaned.insert("translations".into(), Value::Object(cleaned_translations));
    }
    Ok(cleaned)
}

fn choices(choices: &[Value], at: &str) -> Checked<Vec<String>> {
    if choices.len() > MAX_CHOICES {
        return Err(Refusal::new(
            "questions",
            format!(
                "{at}: a question has at most {MAX_CHOICES} choices; this one has {}.",
                choices.len()
            ),
        ));
    }
    let mut cleaned = Vec::with_capacity(choices.len());
    for choice in choices {
        let Value::String(text) = choice else {
            return Err(Refusal::new(
                "questions",
                "Question choices must be strings",
            ));
        };
        if text.trim().is_empty() {
            return Err(Refusal::new(
                "questions",
                "Question choices cannot be empty",
            ));
        }
        let text = self::text("questions", at, choice, true)?;
        unquoted("questions", at, &text)?;
        cleaned.push(text);
    }
    Ok(cleaned)
}

fn link(link: &str, number: usize) -> Checked<()> {
    let lower = link.to_ascii_lowercase();
    if let Some(rest) = lower.strip_prefix("https://") {
        let host = rest.split(['/', '?', '#']).next().unwrap_or_default();
        if host.is_empty() {
            return Err(Refusal::new(
                "questions",
                "Invalid HTTPS URL. Please enter a valid HTTPS link.",
            ));
        }
        return Ok(());
    }
    if lower.starts_with("mailto:") {
        if MAILTO.is_match(link) {
            return Ok(());
        }
        return Err(Refusal::new(
            "questions",
            "Invalid mailto link. Please enter a valid mailto link (e.g., mailto:example@domain.com).",
        ));
    }
    Err(Refusal::new(
        "questions",
        format!("Question {number}: Link must be a URL with one of these schemes: [https, mailto]"),
    ))
}

/// posthog-ios decodes a rating only with a known display and scale (D4).
fn rating(question: &Map<String, Value>, number: usize) -> Checked<()> {
    let at = format!("Question {number}");
    let display = question.get("display").and_then(Value::as_str);
    if !matches!(display, Some("number" | "emoji")) {
        return Err(Refusal::new(
            "questions",
            format!("{at}: a rating's display must be number or emoji."),
        ));
    }
    let scale = question.get("scale").and_then(Value::as_i64);
    let scales: &[i64] = if display == Some("emoji") {
        &[3, 5]
    } else {
        &[2, 3, 5, 7, 10]
    };
    if !scale.is_some_and(|scale| scales.contains(&scale)) {
        let listed: Vec<String> = scales.iter().map(i64::to_string).collect();
        return Err(Refusal::new(
            "questions",
            format!(
                "{at}: a {} rating's scale must be one of {}.",
                display.unwrap_or_default(),
                listed.join(", ")
            ),
        ));
    }
    Ok(())
}

fn validation(rules: &Value) -> Checked<()> {
    let Value::Array(rules) = rules else {
        return Err(Refusal::new(
            "questions",
            "Question validation must be a list of validation rules",
        ));
    };
    let mut lengths: [Option<i64>; 2] = [None, None];
    for rule in rules {
        let Value::Object(rule) = rule else {
            return Err(Refusal::new(
                "questions",
                "Each validation rule must be an object",
            ));
        };
        let kind = rule.get("type").and_then(Value::as_str);
        let slot = match kind {
            Some("min_length") => Some(0),
            Some("max_length") => Some(1),
            Some("email") => None,
            _ => {
                return Err(Refusal::new(
                    "questions",
                    "Validation rule type must be one of: min_length, max_length, email",
                ));
            }
        };
        if let Some(slot) = slot
            && let Some(value) = rule.get("value").filter(|value| !value.is_null())
        {
            match value.as_i64() {
                Some(length) if length > 0 && value.is_i64() => {
                    lengths[slot] = lengths[slot].or(Some(length))
                }
                _ => {
                    return Err(Refusal::new(
                        "questions",
                        format!(
                            "Validation rule value for {} must be a positive integer",
                            kind.unwrap_or_default()
                        ),
                    ));
                }
            }
        }
    }
    if let [Some(min), Some(max)] = lengths
        && min > max
    {
        return Err(Refusal::new(
            "questions",
            "Minimum length cannot be greater than maximum length",
        ));
    }
    Ok(())
}

fn branching(branching: &Value, count: usize, number: usize) -> Checked<()> {
    let refuse = |why: &str| {
        Err(Refusal::new(
            "questions",
            format!("Question {number}: branching {why}"),
        ))
    };
    let Value::Object(branching) = branching else {
        return refuse("must be an object.");
    };
    let in_range = |index: &Value| index.as_u64().is_some_and(|index| (index as usize) < count);
    match branching.get("type").and_then(Value::as_str) {
        Some("next_question" | "end") => Ok(()),
        Some("specific_question") => match branching.get("index") {
            Some(index) if in_range(index) => Ok(()),
            _ => refuse("index must be the index of one of the survey's questions."),
        },
        Some("response_based") => match branching.get("responseValues") {
            Some(Value::Object(targets))
                if targets
                    .values()
                    .all(|target| target == "end" || in_range(target)) =>
            {
                Ok(())
            }
            _ => refuse("responseValues must map each response to a question index or \"end\"."),
        },
        _ => refuse("type must be next_question, end, specific_question or response_based."),
    }
}

/// `code` normalized as the SDKs read it, or why it can't be a language.
fn language(code: &str, base: &str, context: &str) -> Checked<String> {
    let normalized = code.trim().to_lowercase().replace('_', "-");
    if normalized.is_empty() {
        return Err(Refusal::new(
            "translations",
            format!("{context}: translation language code cannot be empty."),
        ));
    }
    if RESERVED_LANGUAGES.contains(&normalized.as_str()) {
        return Err(Refusal::new(
            "translations",
            format!(
                "{context}: '{code}' is not a valid translation language. Set the survey's base language instead."
            ),
        ));
    }
    if !BCP47.is_match(&normalized) {
        return Err(Refusal::new(
            "translations",
            format!(
                "{context}: '{code}' is not a valid language code. Use BCP-47 codes like 'en', 'es', or 'es-MX'."
            ),
        ));
    }
    if normalized == base {
        return Err(Refusal::new(
            "translations",
            format!(
                "{context}: '{code}' matches the survey's base language ('{base}'); remove this translation."
            ),
        ));
    }
    Ok(normalized)
}

fn base_language(value: &Value) -> Checked<String> {
    match value {
        Value::Null => Ok(DEFAULT_LANGUAGE.to_owned()),
        Value::String(text) if text.trim().is_empty() => Ok(DEFAULT_LANGUAGE.to_owned()),
        Value::String(text) => {
            let normalized = text.trim().to_lowercase().replace('_', "-");
            if text.chars().count() > 20
                || RESERVED_LANGUAGES.contains(&normalized.as_str())
                || !BCP47.is_match(&normalized)
            {
                return Err(Refusal::new(
                    "base_language",
                    format!(
                        "'{text}' is not a valid language code. Use BCP-47 codes like 'en', 'es', or 'es-MX'."
                    ),
                ));
            }
            Ok(normalized)
        }
        _ => Err(Refusal::new(
            "base_language",
            "base_language must be a string.",
        )),
    }
}

/// Survey translations: per language, the name, description and appearance texts.
fn translations(value: &Value, base: &str) -> Checked<Option<Map<String, Value>>> {
    let languages = match value {
        Value::Null => return Ok(None),
        Value::Object(languages) => languages,
        _ => {
            return Err(Refusal::new(
                "translations",
                "Translations must be an object",
            ));
        }
    };
    if languages.len() > MAX_LANGUAGES {
        return Err(Refusal::new(
            "translations",
            format!(
                "A survey has at most {MAX_LANGUAGES} translations; this one has {}.",
                languages.len()
            ),
        ));
    }
    let mut cleaned = Map::new();
    for (code, translation) in languages {
        let Value::Object(translation) = translation else {
            return Err(Refusal::new(
                "translations",
                format!("Translation for '{code}' must be an object"),
            ));
        };
        let mut kept = Map::new();
        for field in ["name", "description"].into_iter().chain(APPEARANCE_HTML) {
            if let Some(value) = translation.get(field) {
                let at = format!("Translation for '{code}': '{field}'");
                kept.insert(
                    field.into(),
                    Value::String(text("translations", &at, value, true)?),
                );
            }
        }
        if kept.is_empty() {
            continue;
        }
        let normalized = language(code, base, "Survey translation")?;
        if cleaned.contains_key(&normalized) {
            return Err(Refusal::new(
                "translations",
                format!(
                    "Survey translation: '{code}' collides with another translation for '{normalized}'."
                ),
            ));
        }
        cleaned.insert(normalized, Value::Object(kept));
    }
    Ok(Some(cleaned))
}

fn question_translations(
    value: &Value,
    number: usize,
    choices: Option<&Vec<String>>,
    base: &str,
) -> Checked<Map<String, Value>> {
    let Value::Object(languages) = value else {
        return Err(Refusal::new(
            "questions",
            format!("Question {number}: translations must be an object"),
        ));
    };
    if languages.len() > MAX_LANGUAGES {
        return Err(Refusal::new(
            "questions",
            format!(
                "Question {number}: at most {MAX_LANGUAGES} translations; it has {}.",
                languages.len()
            ),
        ));
    }
    let mut cleaned = Map::new();
    for (code, translation) in languages {
        let Value::Object(translation) = translation else {
            return Err(Refusal::new(
                "questions",
                format!("Question {number}: Translation for '{code}' must be an object"),
            ));
        };
        let mut kept = Map::new();
        for field in QUESTION_HTML {
            if let Some(value) = translation.get(field) {
                let at = format!("Question {number}: Translation '{code}' field '{field}'");
                kept.insert(
                    field.into(),
                    Value::String(text("questions", &at, value, true)?),
                );
            }
        }
        if let Some(value) = truthy(translation.get("link")) {
            let at = format!("Question {number}: Translation '{code}' field 'link'");
            let link = text("questions", &at, value, false)?;
            self::link(&link, number)?;
            kept.insert("link".into(), Value::String(link));
        }
        if let Some(value) = translation.get("choices") {
            let Value::Array(translated) = value else {
                return Err(Refusal::new(
                    "questions",
                    format!(
                        "Question {number}: Translation '{code}' field 'choices' must be a list of strings"
                    ),
                ));
            };
            let at = format!("Question {number}: Translation '{code}' field 'choices'");
            let translated = self::choices(translated, &at)?;
            if let Some(choices) = choices {
                if translated.len() != choices.len() {
                    return Err(Refusal::new(
                        "questions",
                        format!(
                            "Question {number}: Translation '{code}' has {} choices but question has {} choices. Array lengths must match to avoid partial translations.",
                            translated.len(),
                            choices.len()
                        ),
                    ));
                }
                kept.insert("choices".into(), Value::from(translated));
            }
        }
        if kept.is_empty() {
            continue;
        }
        let normalized = language(code, base, &format!("Question {number} translation"))
            .map_err(|refusal| Refusal::new("questions", refusal.detail))?;
        if cleaned.contains_key(&normalized) {
            return Err(Refusal::new(
                "questions",
                format!(
                    "Question {number} translation: '{code}' collides with another translation for '{normalized}'."
                ),
            ));
        }
        cleaned.insert(normalized, Value::Object(kept));
    }
    Ok(cleaned)
}

fn conditions(value: &Value) -> Checked<Option<Map<String, Value>>> {
    let conditions = match value {
        Value::Null => return Ok(None),
        Value::Object(conditions) => conditions,
        _ => return Err(Refusal::new("conditions", "Conditions must be an object")),
    };
    let refuse = |field: &str, why: String| Err(Refusal::new(format!("conditions.{field}"), why));
    if let Some(wait) = conditions
        .get("seenSurveyWaitPeriodInDays")
        .filter(|value| !value.is_null())
        && !wait.as_i64().is_some_and(|days| days > 0 && wait.is_i64())
    {
        return refuse(
            "seenSurveyWaitPeriodInDays",
            "seenSurveyWaitPeriodInDays must be a whole number of days, at least 1.".into(),
        );
    }
    if let Some(Value::Object(actions)) = conditions.get("actions")
        && truthy(actions.get("values")).is_some()
    {
        return refuse(
            "actions",
            "Oxtrail has no actions, so a survey can't be shown on one: leave conditions.actions empty.".into(),
        );
    }
    if truthy(conditions.get("linkedFlagVariant")).is_some() {
        return refuse(
            "linkedFlagVariant",
            "Oxtrail doesn't link surveys to feature flag variants yet.".into(),
        );
    }
    for field in ["url", "selector"] {
        if let Some(value) = conditions.get(field).filter(|value| !value.is_null()) {
            text(format!("conditions.{field}"), field, value, false)?;
        }
    }
    for field in ["urlMatchType", "deviceTypesMatchType"] {
        if let Some(value) = conditions.get(field).filter(|value| !value.is_null())
            && !value
                .as_str()
                .is_some_and(|kind| MATCH_TYPES.contains(&kind))
        {
            return refuse(
                field,
                format!("{field} must be one of {}.", MATCH_TYPES.join(", ")),
            );
        }
    }
    if let Some(Value::String(url)) = conditions.get("url")
        && matches!(
            conditions.get("urlMatchType").and_then(Value::as_str),
            Some("regex" | "not_regex")
        )
        && let Err(why) = pattern(url)
    {
        return refuse(
            "url",
            format!("url is not a regular expression the SDKs can match pages with: {why}"),
        );
    }
    if let Some(value) = conditions
        .get("deviceTypes")
        .filter(|value| !value.is_null())
    {
        match value {
            Value::Array(types) if types.len() > MAX_CONDITION_VALUES => {
                return refuse(
                    "deviceTypes",
                    format!(
                        "deviceTypes has at most {MAX_CONDITION_VALUES} values; it has {}.",
                        types.len()
                    ),
                );
            }
            Value::Array(types) if types.iter().all(Value::is_string) => {}
            _ => {
                return refuse(
                    "deviceTypes",
                    "deviceTypes must be a list of strings.".into(),
                );
            }
        }
    }
    if let Some(value) = conditions.get("events").filter(|value| !value.is_null()) {
        let Value::Object(events) = value else {
            return refuse("events", "events must be an object.".into());
        };
        if let Some(repeated) = events.get("repeatedActivation")
            && !matches!(repeated, Value::Null | Value::Bool(_))
        {
            return refuse(
                "events",
                "events.repeatedActivation must be a boolean.".into(),
            );
        }
        match events.get("values") {
            None | Some(Value::Null) => {}
            Some(Value::Array(values)) if values.len() > MAX_CONDITION_VALUES => {
                return refuse(
                    "events",
                    format!(
                        "events.values has at most {MAX_CONDITION_VALUES} events; it has {}.",
                        values.len()
                    ),
                );
            }
            Some(Value::Array(values))
                if values.iter().all(|event| {
                    event
                        .get("name")
                        .and_then(Value::as_str)
                        .is_some_and(|name| !name.is_empty() && name.chars().count() <= MAX_NAME)
                }) => {}
            Some(_) => {
                return refuse(
                    "events",
                    "events.values must be a list of events, each with a name.".into(),
                );
            }
        }
    }
    Ok(Some(conditions.clone()))
}

/// Compiles a URL condition's pattern, its lone braces read as JavaScript reads them; the error says why it can't.
fn pattern(source: &str) -> Result<(), String> {
    fancy_regex::RegexBuilder::new(&js_braces(source))
        .build()
        .map(drop)
        .map_err(|error| error.to_string())
}

/// `source` with each `{` or `}` that doesn't belong to a `{n}`, `{n,}` or `{n,m}` quantifier escaped.
fn js_braces(source: &str) -> String {
    static QUANTIFIER: LazyLock<Regex> =
        LazyLock::new(|| Regex::new(r"^\{\d+(,\d*)?\}").expect("a valid pattern"));
    let mut out = String::with_capacity(source.len());
    let mut chars = source.char_indices();
    let mut in_class = false;
    while let Some((at, c)) = chars.next() {
        match c {
            '\\' => {
                out.push(c);
                if let Some((_, next)) = chars.next() {
                    out.push(next);
                }
            }
            '[' if !in_class => {
                in_class = true;
                out.push(c);
            }
            ']' if in_class => {
                in_class = false;
                out.push(c);
            }
            '{' if !in_class => match QUANTIFIER.find(&source[at..]) {
                Some(found) => {
                    out.push_str(found.as_str());
                    for _ in 1..found.as_str().chars().count() {
                        chars.next();
                    }
                }
                None => out.push_str("\\{"),
            },
            '}' if !in_class => out.push_str("\\}"),
            _ => out.push(c),
        }
    }
    out
}

fn appearance(value: &Value) -> Checked<Option<Map<String, Value>>> {
    let mut appearance = match value {
        Value::Null => return Ok(None),
        Value::Object(appearance) => appearance.clone(),
        _ => return Err(Refusal::new("appearance", "Appearance must be an object")),
    };
    if appearance.get("position").and_then(Value::as_str) == Some("bottom-right") {
        appearance.insert("position".into(), Value::String("right".into()));
    }
    if let Some(position) = appearance.get("position").filter(|value| !value.is_null())
        && !position
            .as_str()
            .is_some_and(|position| POSITIONS.contains(&position))
    {
        return Err(Refusal::new(
            "appearance",
            format!("position must be one of {}.", POSITIONS.join(", ")),
        ));
    }
    for field in [
        "thankYouMessageDescriptionContentType",
        "introScreenDescriptionContentType",
    ] {
        if let Some(value) = truthy(appearance.get(field))
            && !matches!(value.as_str(), Some("text" | "html"))
        {
            return Err(Refusal::new(
                "appearance",
                format!("{field} must be one of ['text', 'html']"),
            ));
        }
    }
    if let Some(delay) = appearance
        .get("surveyPopupDelaySeconds")
        .filter(|value| !value.is_null())
        && !delay.as_f64().is_some_and(|seconds| seconds >= 0.0)
    {
        return Err(Refusal::new(
            "appearance",
            "Survey popup delay seconds must be a positive integer",
        ));
    }
    if let Some(label) = appearance.get("whiteLabel")
        && !matches!(label, Value::Null | Value::Bool(_))
    {
        return Err(Refusal::new("appearance", "whiteLabel must be a boolean"));
    }
    for field in APPEARANCE_HTML.into_iter().chain(APPEARANCE_RENDERED) {
        if let Some(value) = appearance.get(field).filter(|value| !value.is_null()) {
            text("appearance", field, value, true)?;
        }
    }
    if let Some(value) = appearance
        .get("placeholder")
        .filter(|value| !value.is_null())
    {
        let placeholder = text("appearance", "placeholder", value, false)?;
        unquoted("appearance", "placeholder", &placeholder)?;
    }
    if let Some(kind) = appearance
        .get("widgetType")
        .filter(|value| !value.is_null())
        && !matches!(kind.as_str(), Some("button" | "tab" | "selector"))
    {
        return Err(Refusal::new(
            "appearance",
            "widgetType must be one of button, tab, selector.",
        ));
    }
    for (field, value) in &appearance {
        if value.is_null() {
            continue;
        }
        if field.ends_with("Color") || field.ends_with("Background") {
            if !value.as_str().is_some_and(color) {
                return Err(Refusal::new(
                    "appearance",
                    format!(
                        "{field} must be a CSS color: #rgb, #rrggbb (with or without alpha), a color name, \
                         rgb(), rgba(), hsl(), hsla(), hwb(), lab(), lch(), oklab(), oklch(), color() or var(--name)."
                    ),
                ));
            }
        } else if APPEARANCE_CSS.contains(&field.as_str()) {
            let plain = match value {
                Value::Number(_) => true,
                Value::String(css) => {
                    let lower = css.to_ascii_lowercase();
                    css.chars().count() <= MAX_CSS
                        && !css.contains([';', '{', '}', '<', '>'])
                        && !html::LOADERS.iter().any(|loader| lower.contains(loader))
                }
                _ => false,
            };
            if !plain {
                return Err(Refusal::new(
                    "appearance",
                    format!(
                        "{field} must be a number or a CSS value of at most {MAX_CSS} characters without ; {{ }} < > \\ \
                         and without anything that loads a resource, such as url()."
                    ),
                ));
            }
        }
    }
    Ok(Some(appearance))
}

/// A CSS color as the SDKs write it into a style sheet: one that can't end its declaration or load anything.
fn color(text: &str) -> bool {
    static FUNCTION: LazyLock<Regex> = LazyLock::new(|| {
        Regex::new(
            r"(?i)^(?:(?:rgba?|hsla?|hwb|lab|lch|oklab|oklch|color)\([0-9a-z.,%/+\- ]{1,100}\)|var\(--[a-z0-9_-]{1,100}\))$",
        )
        .expect("a valid pattern")
    });
    let text = text.trim();
    if let Some(hex) = text.strip_prefix('#') {
        return matches!(hex.len(), 3 | 4 | 6 | 8)
            && hex.bytes().all(|byte| byte.is_ascii_hexdigit());
    }
    (1..=40).contains(&text.len()) && text.bytes().all(|byte| byte.is_ascii_alphabetic())
        || FUNCTION.is_match(text)
}

/// Older posthog-js versions write placeholders and choices into a `"`-quoted attribute, which a `"` would end.
fn unquoted(attr: &str, at: &str, text: &str) -> Checked<()> {
    if text.contains('"') {
        return Err(Refusal::new(
            attr,
            format!(
                "{at} can't contain \" (older posthog-js versions put it in an attribute); use “ ” instead."
            ),
        ));
    }
    Ok(())
}

/// `_carry_over_question_ids`: an id-less question takes the id of the one stored question with the same type and
/// text, when no other sent or stored question shares them, so its answers stay with it.
pub fn carry_over_ids(questions: &mut [Map<String, Value>], stored: &[Map<String, Value>]) {
    let content = |question: &Map<String, Value>| {
        (
            question.get("type").map(Value::to_string),
            question.get("question").map(Value::to_string),
        )
    };
    let sent: std::collections::HashSet<String> = questions
        .iter()
        .filter_map(|question| {
            question
                .get("id")
                .and_then(Value::as_str)
                .map(str::to_owned)
        })
        .collect();
    let unclaimed: Vec<&Map<String, Value>> = stored
        .iter()
        .filter(|question| {
            question
                .get("id")
                .and_then(Value::as_str)
                .is_some_and(|id| !sent.contains(id))
        })
        .collect();
    let id_less: Vec<_> = questions
        .iter()
        .filter(|question| !question.contains_key("id"))
        .map(content)
        .collect();
    for question in questions
        .iter_mut()
        .filter(|question| !question.contains_key("id"))
    {
        let key = content(question);
        let matches: Vec<_> = unclaimed
            .iter()
            .filter(|stored| content(stored) == key)
            .collect();
        if matches.len() == 1 && id_less.iter().filter(|other| **other == key).count() == 1 {
            question.insert("id".into(), matches[0]["id"].clone());
        }
    }
}

/// PostHog's `ensure_question_ids`: a question without an id gets a new UUID.
pub fn assign_ids(questions: &mut [Map<String, Value>]) {
    for question in questions {
        if !question.contains_key("id") {
            question.insert("id".into(), Value::String(uuid::Uuid::new_v4().to_string()));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn body(value: Value) -> Map<String, Value> {
        value.as_object().cloned().unwrap()
    }

    fn refused(value: Value) -> String {
        read(&body(value), true, DEFAULT_LANGUAGE)
            .unwrap_err()
            .detail
    }

    #[test]
    fn reads_a_survey() {
        let fields = read(
            &body(json!({
                "name": " Checkout ", "type": "popover",
                "questions": [
                    {"type": "rating", "question": "How was it?", "display": "number", "scale": 10},
                    {"type": "single_choice", "question": "Pick", "choices": ["a", "b"], "translations": {"FR": {"choices": ["x", "y"]}}},
                    {"type": "link", "question": "Read", "link": "https://example.com/docs"}
                ],
                "appearance": {"position": "bottom-right"},
                "conditions": {"url": "/checkout", "urlMatchType": "icontains", "seenSurveyWaitPeriodInDays": 7},
                "responses_limit": 100,
                "start_date": null,
            })),
            true,
            DEFAULT_LANGUAGE,
        )
        .unwrap();
        assert_eq!(fields.name.as_deref(), Some("Checkout"));
        let questions = fields.questions.unwrap();
        assert_eq!(
            questions[1]["translations"],
            json!({"fr": {"choices": ["x", "y"]}})
        );
        assert_eq!(fields.appearance.unwrap().unwrap()["position"], "right");
        assert_eq!(fields.responses_limit, Some(Some(100)));
        assert_eq!(fields.start_date_ms, Some(None));
    }

    #[test]
    fn refuses_what_posthog_and_d4_refuse() {
        let survey =
            |question: Value| json!({"name": "n", "type": "popover", "questions": [question]});
        for (body, why) in [
            (json!({"type": "popover"}), "This field is required."),
            (
                json!({"name": "n", "type": "external_survey"}),
                "Oxtrail doesn't serve hosted surveys (external_survey) yet.",
            ),
            (
                survey(json!({"type": "open"})),
                "Question 1: Question text is required",
            ),
            (
                survey(json!({"type": "nps", "question": "q"})),
                "Question 1: type must be one of open, link, rating, single_choice, multiple_choice.",
            ),
            (
                survey(json!({"type": "rating", "question": "q", "display": "emoji", "scale": 10})),
                "Question 1: a emoji rating's scale must be one of 3, 5.",
            ),
            (
                survey(json!({"type": "rating", "question": "q", "scale": 5})),
                "Question 1: a rating's display must be number or emoji.",
            ),
            (
                survey(json!({"type": "single_choice", "question": "q"})),
                "Question 1: a single_choice question needs choices.",
            ),
            (
                survey(json!({"type": "single_choice", "question": "q", "choices": ["a", ""]})),
                "Question 1: Question choices cannot be empty",
            ),
            (
                survey(json!({"type": "link", "question": "q", "link": "http://x.com"})),
                "Question 1: Link must be a URL with one of these schemes: [https, mailto]",
            ),
            (
                survey(json!({"type": "open", "question": "<img src=x onerror=alert(1)>"})),
                "Question 1: question: the attribute src of <img> must be quoted.",
            ),
            (
                survey(
                    json!({"type": "open", "question": "q", "validation": [{"type": "min_length", "value": 5}, {"type": "max_length", "value": 2}]}),
                ),
                "Question 1: Minimum length cannot be greater than maximum length",
            ),
            (
                survey(
                    json!({"type": "open", "question": "q", "branching": {"type": "specific_question", "index": 1}}),
                ),
                "Question 1: branching index must be the index of one of the survey's questions.",
            ),
            (
                json!({"name": "n", "type": "popover", "conditions": {"actions": {"values": [{"id": 1}]}}}),
                "Oxtrail has no actions, so a survey can't be shown on one: leave conditions.actions empty.",
            ),
            (
                json!({"name": "n", "type": "popover", "conditions": {"seenSurveyWaitPeriodInDays": 1.5}}),
                "seenSurveyWaitPeriodInDays must be a whole number of days, at least 1.",
            ),
            (
                json!({"name": "n", "type": "popover", "schedule": "recurring"}),
                "Oxtrail doesn't repeat surveys yet: schedule may be once or always.",
            ),
            (
                json!({"name": "n", "type": "popover", "linked_flag_id": 3}),
                "Oxtrail doesn't link surveys to feature flags yet.",
            ),
            (
                json!({"name": "n", "type": "popover", "translations": {"english": {"name": "x"}}}),
                "Survey translation: 'english' is not a valid language code. Use BCP-47 codes like 'en', 'es', or 'es-MX'.",
            ),
            (
                json!({"name": "n", "type": "popover", "translations": {"en": {"name": "x"}}}),
                "Survey translation: 'en' matches the survey's base language ('en'); remove this translation.",
            ),
        ] {
            assert_eq!(refused(body.clone()), why, "{body}");
        }
    }

    fn refusal(value: Value) -> Refusal {
        read(&body(value), true, DEFAULT_LANGUAGE).unwrap_err()
    }

    #[test]
    fn refusals_name_their_question_and_condition() {
        let survey =
            |questions: Value| json!({"name": "n", "type": "popover", "questions": questions});
        let open = json!({"type": "open", "question": "q"});
        for (body, attr, why) in [
            (
                survey(json!([open, {"type": "rating", "question": "q", "scale": 5}])),
                "questions.1",
                "Question 2: a rating's display must be number or emoji.",
            ),
            (
                survey(
                    json!([open, open, {"type": "single_choice", "question": "q", "choices": ["a", ""]}]),
                ),
                "questions.2",
                "Question 3: Question choices cannot be empty",
            ),
            (
                survey(json!([open, 7])),
                "questions.1",
                "Question 2: a question must be an object.",
            ),
            (
                survey(
                    json!([{"id": "x", "type": "open", "question": "q"}, open, {"id": "x", "type": "open", "question": "r"}]),
                ),
                "questions.2",
                "Question 3: its id x is question 1's too.",
            ),
            (
                survey(
                    json!([{"type": "open", "question": "q", "translations": {"en": {"question": "r"}}}]),
                ),
                "questions.0",
                "Question 1 translation: 'en' matches the survey's base language ('en'); remove this translation.",
            ),
            (
                json!({"name": "n", "type": "popover", "conditions": {"seenSurveyWaitPeriodInDays": 0}}),
                "conditions.seenSurveyWaitPeriodInDays",
                "seenSurveyWaitPeriodInDays must be a whole number of days, at least 1.",
            ),
            (
                json!({"name": "n", "type": "popover", "conditions": {"url": "/a", "urlMatchType": "glob"}}),
                "conditions.urlMatchType",
                "urlMatchType must be one of regex, not_regex, exact, is_not, icontains, not_icontains.",
            ),
            (
                json!({"name": "n", "type": "popover", "conditions": {"deviceTypes": "Mobile"}}),
                "conditions.deviceTypes",
                "deviceTypes must be a list of strings.",
            ),
            (
                json!({"name": "n", "type": "popover", "conditions": {"events": {"values": [{}]}}}),
                "conditions.events",
                "events.values must be a list of events, each with a name.",
            ),
        ] {
            let refusal = refusal(body.clone());
            assert_eq!(
                (refusal.attr.as_str(), refusal.detail.as_str()),
                (attr, why),
                "{body}"
            );
        }
    }

    #[test]
    fn url_patterns_are_read_as_the_sdks_read_them() {
        let conditions = |url: &str, kind: &str| json!({"name": "n", "type": "popover", "conditions": {"url": url, "urlMatchType": kind}});
        for url in [
            r"^/checkout(/\d+)?$",
            "a{",
            "a{1,",
            "x}",
            "{}",
            "a{2}",
            r"\{",
            "[{]",
            "(?<=a)b",
            "/",
        ] {
            assert!(
                read(&body(conditions(url, "regex")), true, DEFAULT_LANGUAGE).is_ok(),
                "{url}"
            );
        }
        for url in ["(", "[a", "a**", "a)", "(?<x)"] {
            for kind in ["regex", "not_regex"] {
                let refusal = refusal(conditions(url, kind));
                assert_eq!(refusal.attr, "conditions.url", "{url}");
                assert!(
                    refusal.detail.starts_with(
                        "url is not a regular expression the SDKs can match pages with: "
                    ),
                    "{}",
                    refusal.detail
                );
            }
            assert!(read(&body(conditions(url, "icontains")), true, DEFAULT_LANGUAGE).is_ok());
        }
        assert_eq!(js_braces("a{x}{1,2}[{]"), r"a\{x\}{1,2}[{]");
    }

    #[test]
    fn appearance_can_neither_run_nor_load_anything() {
        let appearance =
            |appearance: Value| json!({"name": "n", "type": "popover", "appearance": appearance});
        for allowed in [
            json!({"backgroundColor": "#eeeded", "borderColor": "#c9c6c6ff", "textColor": "black"}),
            json!({"ratingButtonColor": "rgba(0, 0, 0, 0.5)", "widgetColor": "hsl(120 50% 50% / 0.5)"}),
            json!({"submitButtonColor": "var(--brand-1)", "inputBackground": "oklch(70% 0.1 200)"}),
            json!({"maxWidth": "320px", "zIndex": 99999, "boxShadow": "0 4px 12px rgba(0,0,0,.2)"}),
            json!({"fontFamily": "\"Inter\", sans-serif", "placeholder": "Tell us more", "submitButtonText": "<b>Send</b>"}),
            json!({"widgetType": "tab", "widgetLabel": "Feedback", "backgroundColor": null}),
        ] {
            assert!(
                read(&body(appearance(allowed.clone())), true, DEFAULT_LANGUAGE).is_ok(),
                "{allowed}"
            );
        }
        for refused in [
            json!({"backgroundColor": "red; background-image: url(https://x.test/p)"}),
            json!({"backgroundColor": "white} * {background: url(https://x.test/p)"}),
            json!({"textColor": "image-set(\"https://x.test/p\" 1x)"}),
            json!({"borderColor": "#12"}),
            json!({"widgetColor": "rgb(url(x))"}),
            json!({"ratingButtonColor": 3}),
            json!({"boxShadow": "0 0 1px url(https://x.test/p)"}),
            json!({"fontFamily": "a; } body { color: red"}),
            json!({"borderRadius": "\\75rl(x)"}),
            json!({"maxWidth": true}),
            json!({"placeholder": "\" autofocus onfocus=\"alert(1)"}),
            json!({"submitButtonText": "<img src=x onerror=alert(1)>"}),
            json!({"widgetLabel": "<script>alert(1)</script>"}),
            json!({"widgetType": "popup"}),
        ] {
            let refusal = refusal(appearance(refused.clone()));
            assert_eq!(refusal.attr, "appearance", "{refused}");
        }
        let choice = json!({"name": "n", "type": "popover", "questions": [
            {"type": "single_choice", "question": "q", "choices": ["a\" onclick=\"alert(1)"]}
        ]});
        assert_eq!(refusal(choice).attr, "questions.0");
        let translated = json!({"name": "n", "type": "popover", "questions": [
            {"type": "single_choice", "question": "q", "choices": ["a"], "translations": {"fr": {"choices": ["\""]}}}
        ]});
        assert_eq!(refusal(translated).attr, "questions.0");
    }

    #[test]
    fn ids_carry_over_only_when_unambiguous() {
        let stored: Vec<Map<String, Value>> = vec![
            body(json!({"id": "a", "type": "open", "question": "Why?"})),
            body(json!({"id": "b", "type": "open", "question": "Same"})),
            body(json!({"id": "c", "type": "open", "question": "Same"})),
        ];
        let mut sent = vec![
            body(json!({"type": "open", "question": "Why?"})),
            body(json!({"type": "open", "question": "Same"})),
            body(json!({"type": "open", "question": "New"})),
        ];
        carry_over_ids(&mut sent, &stored);
        assert_eq!(sent[0]["id"], "a");
        assert!(!sent[1].contains_key("id") && !sent[2].contains_key("id"));
        assign_ids(&mut sent);
        assert!(sent.iter().all(|question| question["id"].is_string()));
    }
}
