//! Adapted from PostHog's survey viewset (`products/surveys/backend/api/survey.py`, MIT), see THIRD_PARTY_NOTICES.md.
//! The surveys API of the dashboard and the MCP server (docs/compat/surveys.md §3); every write runs in one transaction.

use std::collections::{BTreeMap, HashMap, HashSet};

use axum::extract::{Path, RawQuery, State};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::results::{self, Filters, ReadError, Scope};
use super::validate::{self, DEFAULT_LANGUAGE, Refusal};
use super::{MAX_RUNNING, MAX_RUNNING_BYTES, MAX_SURVEY_BYTES, MAX_SURVEYS};
use crate::api::insights::{user_basic, users};
use crate::api::rows::{Binds, Row, iso};
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{Project, Survey, User};

const DEFAULT_LIMIT: usize = 100;
const EVENTS_INDEX: &str =
    "index_survey_events_by_project_id_and_survey_id_and_kind_and_timestamp_ms";
/// Rows of `survey_events` one transaction of a delete removes.
const DELETE_STEP: u64 = 5_000;
/// Rows one page of the responses list holds at most, as PostHog's.
const MAX_RESPONSES_PAGE: usize = 500;
/// Survey ids `responses_count` takes.
const MAX_IDS: usize = MAX_SURVEYS;
/// Archived responses one survey keeps.
pub const MAX_ARCHIVED: usize = 100_000;
/// Bytes of a question's text `question_labels/` answers; longer texts are cut with `…`.
pub const MAX_LABEL: usize = 200;
/// Surveys `question_labels/` reads at a time.
const LABELS_CHUNK: usize = 10;
/// Bytes of a page's `results` as JSON; the survey or response that would pass it starts the next page.
pub const MAX_PAGE_BYTES: usize = 8 << 20;
/// Fields that change what the SDKs show; a running survey keeps them (docs/compat/surveys.md §3.4).
const LOCKED_WHILE_RUNNING: [&str; 7] = [
    "type",
    "questions",
    "conditions",
    "schedule",
    "enable_partial_responses",
    "translations",
    "base_language",
];

pub fn routes() -> Router<AppState> {
    Router::new()
        .route("/api/projects/{project}/surveys/", get(list).post(create))
        .route("/api/projects/{project}/surveys/stats/", get(global_stats))
        .route(
            "/api/projects/{project}/surveys/responses_count/",
            get(responses_count),
        )
        .route("/api/projects/{project}/surveys/activity/", get(activity))
        .route(
            "/api/projects/{project}/surveys/question_labels/",
            get(question_labels),
        )
        .route(
            "/api/projects/{project}/surveys/{survey}/",
            get(read).patch(update).put(update).delete(delete),
        )
        .route(
            "/api/projects/{project}/surveys/{survey}/launch/",
            post(launch),
        )
        .route("/api/projects/{project}/surveys/{survey}/stop/", post(stop))
        .route(
            "/api/projects/{project}/surveys/{survey}/stats/",
            get(stats),
        )
        .route(
            "/api/projects/{project}/surveys/{survey}/responses/",
            get(responses),
        )
        .route(
            "/api/projects/{project}/surveys/{survey}/responses/{response}/{action}/",
            post(archive_response),
        )
        .route(
            "/api/projects/{project}/surveys/{survey}/archived-response-uuids/",
            get(archived_responses),
        )
        .route(
            "/api/projects/{project}/surveys/{survey}/activity/",
            get(survey_activity),
        )
}

fn invalid(attr: Option<&str>, code: &str, detail: impl Into<String>) -> Response {
    (
        StatusCode::BAD_REQUEST,
        Json(json!({ "type": "validation_error", "code": code, "detail": detail.into(), "attr": attr })),
    )
        .into_response()
}

/// A 400 or 404 a helper answers with; boxed, as a `Response` is large.
type Refused = Box<Response>;

fn refuse(attr: Option<&str>, code: &str, detail: impl Into<String>) -> Refused {
    Box::new(invalid(attr, code, detail))
}

fn refused(refusal: Refusal) -> Response {
    invalid(Some(&refusal.attr), refusal.code, refusal.detail)
}

fn not_found() -> Response {
    (
        StatusCode::NOT_FOUND,
        Json(json!({ "type": "invalid_request", "code": "not_found", "detail": "Not found.", "attr": null })),
    )
        .into_response()
}

/// Why a write stopped: a 400 or 404 to answer, or the database.
enum Failure {
    Answer(Response),
    Database(toasty::Error),
}

impl From<toasty::Error> for Failure {
    fn from(error: toasty::Error) -> Self {
        Self::Database(error)
    }
}

impl Failure {
    fn respond(self) -> Response {
        match self {
            Self::Answer(response) => response,
            Self::Database(error) => unavailable(error),
        }
    }
}

type Written<T> = Result<T, Failure>;

/// A page's answer: `results` first, written one item at a time up to [`MAX_PAGE_BYTES`], then the other keys.
struct Page {
    text: String,
    /// Items written.
    taken: usize,
}

impl Page {
    const START: &str = r#"{"results":["#;

    fn new() -> Self {
        Self {
            text: Self::START.to_owned(),
            taken: 0,
        }
    }

    /// Writes `item` unless it would take the results past [`MAX_PAGE_BYTES`]; the first item is always written.
    fn push(&mut self, item: &str) -> bool {
        let written = self.text.len() - Self::START.len();
        let comma = usize::from(self.taken > 0);
        if self.taken > 0 && written + comma + item.len() > MAX_PAGE_BYTES {
            return false;
        }
        if comma == 1 {
            self.text.push(',');
        }
        self.text.push_str(item);
        self.taken += 1;
        true
    }

    /// Skips an item that is gone, so `next` continues past it.
    fn skip(&mut self) {
        self.taken += 1;
    }

    /// The answer, `rest`'s keys after `results`.
    fn answer(mut self, rest: Value) -> Response {
        let rest = rest.to_string();
        self.text.push(']');
        if rest.len() > 2 {
            self.text.push(',');
            self.text.push_str(&rest[1..]);
        } else {
            self.text.push('}');
        }
        ([(header::CONTENT_TYPE, "application/json")], self.text).into_response()
    }
}

/// The query string, the last value of each key kept.
fn params(query: Option<String>) -> BTreeMap<String, String> {
    query
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default()
}

/// A whole number parameter at least `min` and at most `max`.
fn whole(
    params: &BTreeMap<String, String>,
    key: &str,
    default: usize,
    min: usize,
    max: usize,
) -> Result<usize, Refused> {
    let Some(text) = params.get(key) else {
        return Ok(default);
    };
    match text.trim().parse::<i64>() {
        Ok(number) if number >= min as i64 && number <= max as i64 => Ok(number as usize),
        Ok(number) if number > max as i64 => Err(refuse(
            Some(key),
            "invalid_input",
            format!("{key} is at most {max}; this one is {number}."),
        )),
        Ok(_) => Err(refuse(
            Some(key),
            "invalid_input",
            format!("{key} must be at least {min}."),
        )),
        Err(_) => Err(refuse(
            Some(key),
            "invalid_input",
            "A valid integer is required.",
        )),
    }
}

fn truthy(params: &BTreeMap<String, String>, key: &str) -> Option<bool> {
    params
        .get(key)
        .map(|value| matches!(value.to_ascii_lowercase().as_str(), "true" | "1" | "yes"))
}

const SELECT: &str = "SELECT id, name, description, type, questions, conditions, appearance, schedule, start_date_ms, \
     end_date_ms, archived, responses_limit, enable_partial_responses, translations, base_language, created_by, \
     created_at_ms, updated_at_ms, submissions FROM surveys";
/// One survey by its key: Turso's planner otherwise takes the created-at index and filters the project's surveys.
const BY_KEY: &str = " INDEXED BY sqlite_autoindex_surveys_1 WHERE project_id = ?1 AND id = ?2";

const COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::String,
    Type::I64,
    Type::I64,
    Type::Bool,
    Type::I64,
    Type::Bool,
    Type::String,
    Type::String,
    Type::Bytes,
    Type::I64,
    Type::I64,
    Type::I64,
];

fn survey(project: uuid::Uuid, row: &Row) -> Survey {
    Survey {
        project_id: project,
        id: row.uuid(0),
        name: row.text(1),
        description: row.text(2),
        kind: row.text(3),
        questions: row.text(4),
        conditions: row.optional_text(5),
        appearance: row.optional_text(6),
        schedule: row.optional_text(7),
        start_date_ms: row.optional_int(8),
        end_date_ms: row.optional_int(9),
        archived: row.flag(10),
        responses_limit: row.optional_int(11),
        enable_partial_responses: row.optional_flag(12),
        translations: row.optional_text(13),
        base_language: row.optional_text(14),
        created_by: row.optional_uuid(15),
        created_at_ms: row.int(16),
        updated_at_ms: row.int(17),
        submissions: row.optional_int(18),
    }
}

/// What the list filters by, newest first, by `index_surveys_by_project_id_and_created_at_ms`.
/// The list's filter columns; `?2` asks for descriptions, which only a search reads.
const LISTED: &str = "SELECT id, name, CASE WHEN ?2 THEN description END, type, start_date_ms, end_date_ms, archived, \
     created_by FROM surveys WHERE project_id = ?1 ORDER BY created_at_ms DESC, id DESC";
const LISTED_COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::String,
    Type::String,
    Type::I64,
    Type::I64,
    Type::Bool,
    Type::Bytes,
];
/// Surveys of a list page read and written into the answer at once, so a page never holds all its surveys twice.
const PAGE_CHUNK: usize = 10;

/// A survey as the list's filters see it.
struct Listed {
    id: uuid::Uuid,
    name: String,
    description: String,
    kind: String,
    start_date_ms: Option<i64>,
    end_date_ms: Option<i64>,
    archived: bool,
    created_by: Option<uuid::Uuid>,
}

async fn listed(
    db: &toasty::Db,
    project: uuid::Uuid,
    descriptions: bool,
) -> toasty::Result<Vec<Listed>> {
    let mut binds = Binds::new(project);
    binds.flag(descriptions);
    let rows = binds.query(db, LISTED, LISTED_COLUMNS).await?;
    Ok(rows
        .iter()
        .map(|row| Listed {
            id: row.uuid(0),
            name: row.text(1),
            description: row.text(2),
            kind: row.text(3),
            start_date_ms: row.optional_int(4),
            end_date_ms: row.optional_int(5),
            archived: row.flag(6),
            created_by: row.optional_uuid(7),
        })
        .collect())
}

/// `ids`' surveys, each by its key (Turso seeks no `IN` list on a key's second column), in no order.
async fn by_ids(
    db: &toasty::Db,
    project: uuid::Uuid,
    ids: &[uuid::Uuid],
) -> toasty::Result<Vec<Survey>> {
    let mut binds = Binds::new(project);
    let branches: Vec<String> = ids
        .iter()
        .map(|id| {
            let mark = binds.uuid(*id);
            format!("{SELECT} INDEXED BY sqlite_autoindex_surveys_1 WHERE project_id = ?1 AND id = {mark}")
        })
        .collect();
    let rows = binds
        .query(db, &branches.join(" UNION ALL "), COLUMNS)
        .await?;
    Ok(rows.iter().map(|row| survey(project, row)).collect())
}

async fn one(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    id: uuid::Uuid,
) -> toasty::Result<Option<Survey>> {
    let mut binds = Binds::new(project);
    binds.uuid(id);
    let rows = binds
        .query_on(executor, &format!("{SELECT}{BY_KEY}"), COLUMNS)
        .await?;
    Ok(rows.first().map(|row| survey(project, row)))
}

/// The survey a path names, outside a transaction.
async fn find(state: &AppState, project: &Project, id: &str) -> Result<Survey, Response> {
    let Ok(id) = uuid::Uuid::parse_str(id) else {
        return Err(not_found());
    };
    let mut db = state.db.clone();
    match one(&mut db, project.id, id).await {
        Ok(Some(survey)) => Ok(survey),
        Ok(None) => Err(not_found()),
        Err(error) => Err(unavailable(error)),
    }
}

/// What the SDKs fetch: launched, not stopped, not archived.
fn served(survey: &Survey) -> bool {
    !survey.archived && survey.start_date_ms.is_some() && survey.end_date_ms.is_none()
}

fn parsed(text: Option<&str>) -> Value {
    text.and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

fn objects(text: &str) -> Vec<Map<String, Value>> {
    serde_json::from_str(text).unwrap_or_default()
}

/// PostHog's `SurveySerializer`: every key, `null` for what Oxtrail doesn't store.
fn survey_json(survey: &Survey, users: &HashMap<uuid::Uuid, User>) -> Value {
    json!({
        "id": survey.id,
        "name": survey.name,
        "description": survey.description,
        "type": survey.kind,
        "schedule": survey.schedule.as_deref().unwrap_or("once"),
        "linked_flag": null,
        "linked_flag_id": null,
        "linked_insight_id": null,
        "targeting_flag": null,
        "internal_targeting_flag": null,
        "questions": parsed(Some(&survey.questions)),
        "conditions": parsed(survey.conditions.as_deref()),
        "appearance": parsed(survey.appearance.as_deref()),
        "created_at": iso(survey.created_at_ms),
        "created_by": user_basic(users, survey.created_by),
        "start_date": survey.start_date_ms.map(iso),
        "end_date": survey.end_date_ms.map(iso),
        "archived": survey.archived,
        "responses_limit": survey.responses_limit,
        "feature_flag_keys": [
            { "key": "linked_flag_key", "value": null },
            { "key": "targeting_flag_key", "value": null },
            { "key": "internal_targeting_flag_key", "value": null },
            { "key": "internal_response_sampling_flag_key", "value": null },
        ],
        "iteration_count": null,
        "iteration_frequency_days": null,
        "repeat_until_stopped": false,
        "iteration_start_dates": null,
        "current_iteration": null,
        "current_iteration_start_date": null,
        "response_sampling_start_date": null,
        "response_sampling_interval_type": "week",
        "response_sampling_interval": null,
        "response_sampling_limit": null,
        "response_sampling_daily_limits": null,
        "enable_partial_responses": survey.enable_partial_responses.unwrap_or(false),
        "enable_iframe_embedding": false,
        "base_language": survey.base_language.as_deref().unwrap_or(DEFAULT_LANGUAGE),
        "translations": parsed(survey.translations.as_deref()),
        "user_access_level": "editor",
        "form_content": null,
    })
}

async fn respond(state: &AppState, survey: &Survey, status: StatusCode) -> Response {
    let mut db = state.db.clone();
    match users(&mut db).await {
        Ok(users) => (status, Json(survey_json(survey, &users))).into_response(),
        Err(error) => unavailable(error),
    }
}

async fn list(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let params = params(query);
    let (limit, offset) = match (
        whole(&params, "limit", DEFAULT_LIMIT, 1, MAX_SURVEYS),
        whole(&params, "offset", 0, 0, usize::MAX >> 1),
    ) {
        (Ok(limit), Ok(offset)) => (limit, offset),
        (Err(response), _) | (_, Err(response)) => return *response,
    };
    let search = params.get("search").map(|search| search.to_lowercase());
    let mut db = state.db.clone();
    let listed = listed(&state.db, project.id, search.is_some()).await;
    let (surveys, users) = match (listed, users(&mut db).await) {
        (Ok(surveys), Ok(users)) => (surveys, users),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let ids: Option<HashSet<String>> = params
        .get("ids")
        .map(|ids| ids.split(',').map(|id| id.trim().to_lowercase()).collect());
    let creators: Option<HashSet<String>> = params
        .get("created_by")
        .map(|ids| ids.split(',').map(|id| id.trim().to_lowercase()).collect());
    let kept: Vec<uuid::Uuid> = surveys
        .iter()
        .filter(|survey| {
            truthy(&params, "archived").is_none_or(|archived| survey.archived == archived)
                && match params.get("status").map(String::as_str) {
                    Some("draft") => survey.start_date_ms.is_none(),
                    Some("running") => {
                        survey.start_date_ms.is_some() && survey.end_date_ms.is_none()
                    }
                    Some("complete") => survey.end_date_ms.is_some(),
                    _ => true,
                }
                && params.get("type").is_none_or(|kind| *kind == survey.kind)
                && search.as_ref().is_none_or(|search| {
                    survey.name.to_lowercase().contains(search.as_str())
                        || survey.description.to_lowercase().contains(search.as_str())
                })
                && ids
                    .as_ref()
                    .is_none_or(|ids| ids.contains(&survey.id.to_string()))
                && creators.as_ref().is_none_or(|creators| {
                    survey
                        .created_by
                        .is_some_and(|creator| creators.contains(&creator.to_string()))
                })
                && params.get("linked_flag_id").is_none_or(String::is_empty)
        })
        .map(|survey| survey.id)
        .collect();
    drop(surveys);
    let count = kept.len();
    let url = |offset: usize| {
        let mut next = params.clone();
        next.insert("limit".into(), limit.to_string());
        next.insert("offset".into(), offset.to_string());
        let query: String = form_urlencoded::Serializer::new(String::new())
            .extend_pairs(&next)
            .finish();
        format!("/api/projects/{}/surveys/?{query}", project.number)
    };
    let page_ids: Vec<uuid::Uuid> = kept.into_iter().skip(offset).take(limit).collect();
    let mut page = Page::new();
    'chunks: for chunk in page_ids.chunks(PAGE_CHUNK) {
        let mut found: HashMap<uuid::Uuid, Survey> =
            match by_ids(&state.db, project.id, chunk).await {
                Ok(found) => found
                    .into_iter()
                    .map(|survey| (survey.id, survey))
                    .collect(),
                Err(error) => return unavailable(error),
            };
        for id in chunk {
            // A survey deleted since the filters read it is left out.
            let Some(survey) = found.remove(id) else {
                page.skip();
                continue;
            };
            if !page.push(&survey_json(&survey, &users).to_string()) {
                break 'chunks;
            }
        }
    }
    let end = offset + page.taken;
    page.answer(json!({
        "count": count,
        "next": (end < count).then(|| url(end)),
        "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
    }))
}

async fn read(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match find(&state, &project, &id).await {
        Ok(survey) => respond(&state, &survey, StatusCode::OK).await,
        Err(response) => response,
    }
}

fn object(body: Value) -> Result<Map<String, Value>, Refused> {
    match body {
        Value::Object(body) => Ok(body),
        _ => Err(refuse(None, "parse_error", "Expected a JSON object.")),
    }
}

fn questions_text(questions: Vec<Map<String, Value>>) -> String {
    Value::Array(questions.into_iter().map(Value::Object).collect()).to_string()
}

/// PostHog's appearance on create: the thank-you message on unless the body says otherwise.
fn with_defaults(appearance: Option<Map<String, Value>>) -> Map<String, Value> {
    let mut merged = Map::new();
    merged.insert("displayThankYouMessage".into(), Value::Bool(true));
    merged.insert(
        "thankYouMessageHeader".into(),
        Value::String("Thank you for your feedback!".into()),
    );
    merged.extend(appearance.unwrap_or_default());
    merged
}

/// A widget with no `widgetType` gets the tab and label PostHog's editor gives one, since no SDK shows it otherwise.
fn widget_defaults(survey: &mut Survey) {
    if survey.kind != "widget" {
        return;
    }
    let mut appearance = match parsed(survey.appearance.as_deref()) {
        Value::Object(appearance) => appearance,
        _ => Map::new(),
    };
    if appearance
        .get("widgetType")
        .is_some_and(|kind| !kind.is_null())
    {
        return;
    }
    appearance.insert("widgetType".into(), Value::String("tab".into()));
    if appearance.get("widgetLabel").is_none_or(Value::is_null) {
        appearance.insert("widgetLabel".into(), Value::String("Feedback".into()));
    }
    survey.appearance = Some(Value::Object(appearance).to_string());
}

/// The survey as it would be stored: within its bound, not shuffling questions that branch, and with no
/// translation into its own base language.
fn fits(survey: &Survey) -> Result<(), Refused> {
    let size = survey.name.len()
        + survey.description.len()
        + survey.questions.len()
        + [&survey.conditions, &survey.appearance, &survey.translations]
            .iter()
            .map(|text| text.as_ref().map_or(0, String::len))
            .sum::<usize>();
    if size > MAX_SURVEY_BYTES {
        return Err(refuse(
            None,
            "invalid_input",
            format!(
                "A survey is at most {MAX_SURVEY_BYTES} bytes of text and JSON; this one is {size}."
            ),
        ));
    }
    let shuffles = parsed(survey.appearance.as_deref())
        .get("shuffleQuestions")
        .is_some_and(|shuffle| shuffle.as_bool() == Some(true));
    if shuffles
        && objects(&survey.questions).iter().any(|question| {
            question
                .get("branching")
                .is_some_and(|rule| !rule.is_null())
        })
    {
        return Err(refuse(
            None,
            "invalid_input",
            "Question shuffling and question branching cannot be used together. Please disable one of these features.",
        ));
    }
    let base = survey.base_language.as_deref().unwrap_or(DEFAULT_LANGUAGE);
    let translated = |translations: Option<&Value>| {
        translations
            .and_then(Value::as_object)
            .is_some_and(|languages| languages.contains_key(base))
    };
    if translated(Some(&parsed(survey.translations.as_deref())))
        || objects(&survey.questions)
            .iter()
            .any(|question| translated(question.get("translations")))
    {
        return Err(refuse(
            Some("base_language"),
            "translation_language_matches_base",
            format!(
                "'{base}' already exists as a translation key on this survey. Remove the translation first, or \
                 pick a different base language."
            ),
        ));
    }
    Ok(())
}

/// PostHog's `_free_name_hint`.
fn free_name_hint(name: &str, taken: &HashSet<String>) -> String {
    let free = (2..)
        .map(|n| format!("{name} ({n})"))
        .find(|candidate| !taken.contains(candidate))
        .unwrap_or_default();
    if free.chars().count() > validate::MAX_NAME {
        "Use a different name.".into()
    } else {
        format!("Use a different name, such as \"{free}\".")
    }
}

async fn names(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
) -> toasty::Result<Vec<(uuid::Uuid, String)>> {
    let rows = Binds::new(project)
        .query_on(
            executor,
            "SELECT id, name FROM surveys WHERE project_id = ?1",
            &[Type::Bytes, Type::String],
        )
        .await?;
    Ok(rows.iter().map(|row| (row.uuid(0), row.text(1))).collect())
}

/// Refuses `survey`'s name when another survey of the project has it.
async fn unique_name(
    executor: &mut dyn toasty::Executor,
    survey: &Survey,
    creating: bool,
) -> Written<()> {
    let names = names(executor, survey.project_id).await?;
    if !names
        .iter()
        .any(|(id, name)| *id != survey.id && *name == survey.name)
    {
        return Ok(());
    }
    let taken: HashSet<String> = names.into_iter().map(|(_, name)| name).collect();
    let another = if creating { "a" } else { "another" };
    Err(Failure::Answer(invalid(
        None,
        "unique",
        format!(
            "There is already {another} survey with this name. {}",
            free_name_hint(&survey.name, &taken)
        ),
    )))
}

async fn count(
    executor: &mut dyn toasty::Executor,
    project: uuid::Uuid,
    condition: &str,
) -> toasty::Result<usize> {
    let rows = Binds::new(project)
        .query_on(
            executor,
            &format!("SELECT count(*) FROM surveys WHERE project_id = ?1{condition}"),
            &[Type::I64],
        )
        .await?;
    Ok(rows.first().map_or(0, |row| row.int(0)) as usize)
}

/// Refuses a survey that would start being served when [`MAX_RUNNING`] already are, or that would take the
/// project's served texts past [`MAX_RUNNING_BYTES`] by starting or growing.
async fn room_to_run(
    executor: &mut dyn toasty::Executor,
    before: Option<&Survey>,
    after: &Survey,
) -> Written<()> {
    if !served(after) {
        return Ok(());
    }
    let was = before.filter(|before| served(before));
    if was.is_none() {
        let running = count(
            executor,
            after.project_id,
            " AND NOT archived AND start_date_ms IS NOT NULL AND end_date_ms IS NULL",
        )
        .await?;
        if running >= MAX_RUNNING {
            return Err(Failure::Answer(invalid(
                None,
                "invalid_input",
                format!(
                    "A project runs at most {MAX_RUNNING} surveys at once, and {running} are running: stop one first."
                ),
            )));
        }
    }
    let size = served_bytes(after);
    if was.is_some_and(|before| served_bytes(before) >= size) {
        return Ok(());
    }
    let mut binds = Binds::new(after.project_id);
    binds.uuid(after.id);
    let rows = binds.query_on(executor, SERVED_BYTES, &[Type::I64]).await?;
    let others = rows.first().map_or(0, |row| row.int(0)) as usize;
    if others + size > MAX_RUNNING_BYTES {
        return Err(Failure::Answer(invalid(
            None,
            "invalid_input",
            format!(
                "A project's running surveys are served in at most {MAX_RUNNING_BYTES} bytes of names, questions, \
                 conditions, appearance and translations; with this one they would take {}. Stop a survey or \
                 shorten this one.",
                others + size
            ),
        )));
    }
    Ok(())
}

/// Bytes of the texts the SDKs are served of `survey`, as [`MAX_RUNNING_BYTES`] counts them.
fn served_bytes(survey: &Survey) -> usize {
    survey.name.len()
        + survey.questions.len()
        + [&survey.conditions, &survey.appearance, &survey.translations]
            .iter()
            .map(|text| text.as_ref().map_or(0, String::len))
            .sum::<usize>()
}

/// [`served_bytes`] of the project's running surveys other than `?2`.
const SERVED_BYTES: &str = "SELECT coalesce(sum(octet_length(name) + octet_length(questions) \
     + coalesce(octet_length(conditions), 0) + coalesce(octet_length(appearance), 0) \
     + coalesce(octet_length(translations), 0)), 0) FROM surveys WHERE project_id = ?1 AND id != ?2 AND NOT archived \
     AND start_date_ms IS NOT NULL AND end_date_ms IS NULL";

/// Whether the survey has a response: a `survey sent`, or a dismissal or abandonment with an answer.
async fn has_responses(
    executor: &mut dyn toasty::Executor,
    survey: &Survey,
) -> toasty::Result<bool> {
    let mut binds = Binds::new(survey.project_id);
    binds.uuid(survey.id);
    let rows = binds
        .query_on(executor, &responded(), &[Type::Bool])
        .await?;
    Ok(rows.first().is_some_and(|row| row.flag(0)))
}

/// Whether survey `?2` has a response event, one index range per kind.
fn responded() -> String {
    let exists = |kind: &str, partial: &str| {
        format!(
            "EXISTS (SELECT 1 FROM survey_events INDEXED BY {EVENTS_INDEX} WHERE project_id = ?1 AND survey_id = ?2 \
             AND kind = '{kind}'{partial})"
        )
    };
    format!(
        "SELECT {} OR {} OR {}",
        exists("sent", ""),
        exists("dismissed", " AND partially_completed"),
        exists("abandoned", " AND partially_completed")
    )
}

async fn insert(executor: &mut dyn toasty::Executor, survey: &Survey) -> toasty::Result<()> {
    let (columns, values) = columns(survey);
    let names: Vec<&str> = columns.iter().map(|(name, _)| *name).collect();
    let marks: Vec<String> = columns.iter().map(|(_, mark)| mark.clone()).collect();
    values
        .execute_on(
            executor,
            &format!(
                "INSERT INTO surveys (project_id, id, {}) VALUES (?1, ?2, {})",
                names.join(", "),
                marks.join(", ")
            ),
        )
        .await
        .map(drop)
}

async fn save(executor: &mut dyn toasty::Executor, survey: &Survey) -> toasty::Result<()> {
    let (columns, values) = columns(survey);
    let set: Vec<String> = columns
        .iter()
        .map(|(name, mark)| format!("{name} = {mark}"))
        .collect();
    values
        .execute_on(
            executor,
            &format!(
                "UPDATE surveys SET {} WHERE project_id = ?1 AND id = ?2",
                set.join(", ")
            ),
        )
        .await
        .map(drop)
}

/// Every column but the key, each with its placeholder or `NULL`; `?1` and `?2` are the key.
fn columns(survey: &Survey) -> (Vec<(&'static str, String)>, Binds) {
    let mut binds = Binds::new(survey.project_id);
    binds.uuid(survey.id);
    let null = || "NULL".to_owned();
    let columns = vec![
        ("name", binds.text(&survey.name)),
        ("description", binds.text(&survey.description)),
        ("type", binds.text(&survey.kind)),
        ("questions", binds.text(&survey.questions)),
        (
            "conditions",
            survey
                .conditions
                .as_deref()
                .map_or_else(null, |text| binds.text(text)),
        ),
        (
            "appearance",
            survey
                .appearance
                .as_deref()
                .map_or_else(null, |text| binds.text(text)),
        ),
        (
            "schedule",
            survey
                .schedule
                .as_deref()
                .map_or_else(null, |text| binds.text(text)),
        ),
        (
            "start_date_ms",
            survey.start_date_ms.map_or_else(null, |ms| binds.int(ms)),
        ),
        (
            "end_date_ms",
            survey.end_date_ms.map_or_else(null, |ms| binds.int(ms)),
        ),
        ("archived", binds.flag(survey.archived)),
        (
            "responses_limit",
            survey
                .responses_limit
                .map_or_else(null, |limit| binds.int(limit)),
        ),
        (
            "enable_partial_responses",
            survey
                .enable_partial_responses
                .map_or_else(null, |flag| binds.flag(flag)),
        ),
        (
            "translations",
            survey
                .translations
                .as_deref()
                .map_or_else(null, |text| binds.text(text)),
        ),
        (
            "base_language",
            survey
                .base_language
                .as_deref()
                .map_or_else(null, |text| binds.text(text)),
        ),
        (
            "created_by",
            survey.created_by.map_or_else(null, |user| binds.uuid(user)),
        ),
        ("created_at_ms", binds.int(survey.created_at_ms)),
        ("updated_at_ms", binds.int(survey.updated_at_ms)),
    ];
    (columns, binds)
}

/// Runs `work` in one transaction: committed when it succeeds, rolled back when it answers otherwise.
macro_rules! transaction {
    ($state:expr, |$tx:ident| $work:expr) => {{
        let mut db = $state.db.clone();
        match db.transaction().await {
            Err(error) => Err(Failure::Database(error)),
            Ok(mut transaction) => {
                let outcome: Written<_> = {
                    let $tx: &mut dyn toasty::Executor = &mut transaction;
                    $work.await
                };
                match outcome {
                    Ok(value) => transaction.commit().await.map(|()| value).map_err(Failure::Database),
                    Err(failure) => {
                        if let Err(error) = transaction.rollback().await {
                            tracing::error!(%error, "rolling back a survey change failed");
                        }
                        Err(failure)
                    }
                }
            }
        }
    }};
}

async fn create(
    CurrentUser(user): CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let body = match object(body) {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let fields = match validate::read(&body, true, DEFAULT_LANGUAGE) {
        Ok(fields) => fields,
        Err(refusal) => return refused(refusal),
    };
    let mut questions = fields.questions.unwrap_or_default();
    validate::assign_ids(&mut questions);
    let now = now_ms();
    let mut survey = Survey {
        project_id: project.id,
        id: uuid::Uuid::now_v7(),
        name: fields.name.unwrap_or_default(),
        description: fields.description.unwrap_or_default(),
        kind: fields.kind.unwrap_or_default(),
        questions: questions_text(questions),
        conditions: fields
            .conditions
            .flatten()
            .map(|conditions| Value::Object(conditions).to_string()),
        appearance: Some(Value::Object(with_defaults(fields.appearance.flatten())).to_string()),
        schedule: Some(fields.schedule.flatten().unwrap_or_else(|| "once".into())),
        start_date_ms: fields.start_date_ms.flatten(),
        end_date_ms: fields.end_date_ms.flatten(),
        archived: fields.archived.unwrap_or(false),
        responses_limit: fields.responses_limit.flatten(),
        enable_partial_responses: fields.enable_partial_responses.flatten(),
        translations: fields
            .translations
            .flatten()
            .map(|translations| Value::Object(translations).to_string()),
        base_language: fields.base_language,
        created_by: Some(user.id),
        created_at_ms: now,
        updated_at_ms: now,
        submissions: None,
    };
    widget_defaults(&mut survey);
    if let Err(response) = fits(&survey) {
        return *response;
    }
    let written: Written<()> = transaction!(state, |tx| async {
        let surveys = count(tx, project.id, "").await?;
        if surveys >= MAX_SURVEYS {
            return Err(Failure::Answer(invalid(
                None,
                "invalid_input",
                format!(
                    "A project keeps at most {MAX_SURVEYS} surveys, archived ones included: delete one first."
                ),
            )));
        }
        unique_name(tx, &survey, true).await?;
        room_to_run(tx, None, &survey).await?;
        insert(tx, &survey).await?;
        Ok(())
    });
    if let Err(failure) = written {
        return failure.respond();
    }
    if served(&survey) {
        state.surveys.forget(project.id);
    }
    respond(&state, &survey, StatusCode::CREATED).await
}

/// The stored value of `field` differs from what the request set.
fn changes(field: &str, before: &Survey, after: &Survey) -> bool {
    match field {
        "type" => before.kind != after.kind,
        "questions" => parsed(Some(&before.questions)) != parsed(Some(&after.questions)),
        "conditions" => parsed(before.conditions.as_deref()) != parsed(after.conditions.as_deref()),
        "schedule" => {
            before.schedule.as_deref().unwrap_or("once")
                != after.schedule.as_deref().unwrap_or("once")
        }
        "enable_partial_responses" => {
            before.enable_partial_responses.unwrap_or(false)
                != after.enable_partial_responses.unwrap_or(false)
        }
        "translations" => {
            parsed(before.translations.as_deref()) != parsed(after.translations.as_deref())
        }
        "base_language" => {
            before.base_language.as_deref().unwrap_or(DEFAULT_LANGUAGE)
                != after.base_language.as_deref().unwrap_or(DEFAULT_LANGUAGE)
        }
        _ => false,
    }
}

/// `before` with the request's fields; questions keep their ids where PostHog's carry-over finds them.
fn merged(before: &Survey, fields: validate::Fields, now: i64) -> Survey {
    let mut after = before.clone();
    if let Some(name) = fields.name {
        after.name = name;
    }
    if let Some(description) = fields.description {
        after.description = description;
    }
    if let Some(kind) = fields.kind {
        after.kind = kind;
    }
    if let Some(mut questions) = fields.questions {
        validate::carry_over_ids(&mut questions, &objects(&before.questions));
        after.questions = questions_text(questions);
    }
    let text =
        |object: Option<Map<String, Value>>| object.map(|object| Value::Object(object).to_string());
    if let Some(conditions) = fields.conditions {
        after.conditions = text(conditions);
    }
    if let Some(appearance) = fields.appearance {
        after.appearance = text(appearance);
    }
    if let Some(schedule) = fields.schedule {
        after.schedule = schedule;
    }
    if let Some(start) = fields.start_date_ms {
        after.start_date_ms = start;
    }
    if let Some(end) = fields.end_date_ms {
        after.end_date_ms = end;
    }
    if let Some(archived) = fields.archived {
        after.archived = archived;
    }
    if let Some(limit) = fields.responses_limit {
        after.responses_limit = limit;
    }
    if let Some(partial) = fields.enable_partial_responses {
        after.enable_partial_responses = partial;
    }
    if let Some(translations) = fields.translations {
        after.translations = text(translations);
    }
    if let Some(language) = fields.base_language {
        after.base_language = Some(language);
    }
    after.updated_at_ms = now;
    after
}

/// D9: a running survey keeps what the SDKs show; one with responses keeps its questions.
async fn editable(
    executor: &mut dyn toasty::Executor,
    before: &Survey,
    after: &Survey,
) -> Written<()> {
    let running = before.start_date_ms.is_some() && before.end_date_ms.is_none();
    if running
        && let Some(field) = LOCKED_WHILE_RUNNING
            .into_iter()
            .find(|field| changes(field, before, after))
    {
        return Err(Failure::Answer(invalid(
            Some(field),
            "invalid_input",
            format!(
                "A running survey's {field} can't change: stop it first. While it runs, its name, description, \
                 appearance, dates and responses limit can."
            ),
        )));
    }
    if changes("questions", before, after) && has_responses(executor, before).await? {
        return Err(Failure::Answer(invalid(
            Some("questions"),
            "invalid_input",
            "This survey has responses, so its questions can't change: their answers would no longer match. \
             Create a new survey to ask other questions.",
        )));
    }
    Ok(())
}

async fn update(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<Value>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return not_found();
    };
    let body = match object(body) {
        Ok(body) => body,
        Err(response) => return *response,
    };
    let written: Written<(Survey, Survey)> = transaction!(state, |tx| async {
        let Some(before) = one(tx, project.id, id).await? else {
            return Err(Failure::Answer(not_found()));
        };
        let base = before
            .base_language
            .clone()
            .unwrap_or_else(|| DEFAULT_LANGUAGE.into());
        let fields = validate::read(&body, false, &base)
            .map_err(|refusal| Failure::Answer(refused(refusal)))?;
        let mut after = merged(&before, fields, now_ms());
        widget_defaults(&mut after);
        editable(tx, &before, &after).await?;
        let mut questions = objects(&after.questions);
        validate::assign_ids(&mut questions);
        after.questions = questions_text(questions);
        fits(&after).map_err(|refused| Failure::Answer(*refused))?;
        if after.name != before.name {
            unique_name(tx, &after, false).await?;
        }
        room_to_run(tx, Some(&before), &after).await?;
        save(tx, &after).await?;
        Ok((before, after))
    });
    match written {
        Ok((before, after)) => {
            if served(&before) || served(&after) {
                state.surveys.forget(project.id);
            }
            respond(&state, &after, StatusCode::OK).await
        }
        Err(failure) => failure.respond(),
    }
}

/// Launches or stops the survey at `id`: `change` returns the survey to save, or `None` when nothing changes.
async fn lifecycle(
    state: &AppState,
    project: &str,
    id: &str,
    change: fn(&Survey, i64) -> Result<Option<Survey>, Refused>,
) -> Response {
    let project = match find_project(state, project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(id) else {
        return not_found();
    };
    let written: Written<(Survey, Survey)> = transaction!(state, |tx| async {
        let Some(before) = one(tx, project.id, id).await? else {
            return Err(Failure::Answer(not_found()));
        };
        let Some(after) = change(&before, now_ms()).map_err(|refused| Failure::Answer(*refused))?
        else {
            return Ok((before.clone(), before));
        };
        room_to_run(tx, Some(&before), &after).await?;
        save(tx, &after).await?;
        Ok((before, after))
    });
    match written {
        Ok((before, after)) => {
            if served(&before) != served(&after) {
                state.surveys.forget(project.id);
            }
            respond(state, &after, StatusCode::OK).await
        }
        Err(failure) => failure.respond(),
    }
}

async fn launch(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    lifecycle(&state, &project, &id, |survey, now| {
        if survey.archived {
            return Err(refuse(
                None,
                "invalid_input",
                "Cannot launch an archived survey. Unarchive it first.",
            ));
        }
        if survey.end_date_ms.is_some_and(|end| end <= now) {
            return Err(refuse(
                None,
                "invalid_input",
                "Cannot launch a survey with end_date in the past. Extend the end_date first.",
            ));
        }
        if survey.start_date_ms.is_some_and(|start| start <= now) {
            return Ok(None);
        }
        let mut launched = survey.clone();
        launched.start_date_ms = Some(now);
        launched.updated_at_ms = now;
        Ok(Some(launched))
    })
    .await
}

async fn stop(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    lifecycle(&state, &project, &id, |survey, now| {
        if survey.archived {
            return Err(refuse(
                None,
                "invalid_input",
                "Cannot stop an archived survey. Unarchive it first if needed.",
            ));
        }
        if survey.end_date_ms.is_some_and(|end| end <= now) {
            return Ok(None);
        }
        let mut stopped = survey.clone();
        stopped.end_date_ms = Some(now);
        stopped.updated_at_ms = now;
        Ok(Some(stopped))
    })
    .await
}

/// PostHog's hard delete. It runs to its end when the client leaves.
async fn delete(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return not_found();
    };
    crate::db::detached(remove(state, project.id, id)).await
}

/// The tables that hold a survey's rows, each with the index its `project_id, survey_id` range is read through.
const SURVEY_ROWS: [(&str, &str); 3] = [
    ("survey_events", EVENTS_INDEX),
    (
        "survey_submissions",
        "sqlite_autoindex_survey_submissions_1",
    ),
    (
        "survey_archived_responses",
        "sqlite_autoindex_survey_archived_responses_1",
    ),
];

/// Deletes a survey's rows of `table`; `limit` such as ` LIMIT 5000`.
fn rows_of(table: &str, index: &str, limit: &str) -> String {
    format!(
        "DELETE FROM {table} WHERE rowid IN (SELECT rowid FROM {table} INDEXED BY {index} \
         WHERE project_id = ?1 AND survey_id = ?2{limit})"
    )
}

/// Deletes the survey's rows [`DELETE_STEP`] a transaction, so the writer keeps its turns, then the survey with the
/// rows that arrived meanwhile; a delete cut short leaves the survey with fewer rows.
async fn remove(state: AppState, project: uuid::Uuid, id: uuid::Uuid) -> Response {
    match one(&mut state.db.clone(), project, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(error) => return unavailable(error),
    }
    for (table, index) in SURVEY_ROWS {
        let step = rows_of(table, index, &format!(" LIMIT {DELETE_STEP}"));
        loop {
            let deleted: Written<u64> = transaction!(state, |tx| async {
                let mut binds = Binds::new(project);
                binds.uuid(id);
                Ok(binds.execute_on(tx, &step).await?)
            });
            match deleted {
                Ok(count) if count < DELETE_STEP => break,
                Ok(_) => {}
                Err(failure) => return failure.respond(),
            }
        }
    }
    let written: Written<Survey> = transaction!(state, |tx| async {
        let Some(survey) = one(tx, project, id).await? else {
            return Err(Failure::Answer(not_found()));
        };
        let rest = SURVEY_ROWS.map(|(table, index)| rows_of(table, index, ""));
        for sql in rest
            .iter()
            .map(String::as_str)
            .chain(["DELETE FROM surveys WHERE project_id = ?1 AND id = ?2"])
        {
            let mut binds = Binds::new(project);
            binds.uuid(id);
            binds.execute_on(tx, sql).await?;
        }
        Ok(survey)
    });
    match written {
        Ok(survey) => {
            if served(&survey) {
                state.surveys.forget(project);
            }
            StatusCode::NO_CONTENT.into_response()
        }
        Err(failure) => failure.respond(),
    }
}

/// `date_from` / `date_to` (or `since` / `until`) as PostHog's survey results read them.
fn window(
    params: &BTreeMap<String, String>,
    keys: [&str; 2],
    now: i64,
) -> Result<(Option<i64>, Option<i64>), Refused> {
    let mut found = [None, None];
    for (at, key) in keys.iter().enumerate() {
        if let Some(text) = params.get(*key).filter(|text| !text.is_empty()) {
            found[at] = Some(results::date(text, now, at == 1).ok_or_else(|| {
                refuse(
                    Some(key),
                    "invalid_input",
                    "Invalid date format. Use an ISO 8601 timestamp with timezone (e.g. 2024-01-01T00:00:00Z) or a \
                     relative date such as -7d, -24h or -1m.",
                )
            })?);
        }
    }
    if let [Some(from), Some(to)] = found
        && from > to
    {
        return Err(refuse(
            Some(keys[0]),
            "invalid_input",
            format!("{} must be before {}", keys[0], keys[1]),
        ));
    }
    Ok((found[0], found[1]))
}

fn too_many(keys: &str) -> Response {
    invalid(
        None,
        "invalid_input",
        format!(
            "This range holds more than {} survey responses; ask for a shorter one with {keys}.",
            results::MAX_RESULT_EVENTS
        ),
    )
}

fn read_failed(error: ReadError, keys: &str) -> Response {
    match error {
        ReadError::TooMany => too_many(keys),
        ReadError::TooLarge => invalid(
            None,
            "invalid_input",
            format!(
                "This range's survey responses hold more than {} MiB, the most one request reads; ask for a shorter \
                 one with {keys}.",
                results::MAX_RESULT_BYTES >> 20
            ),
        ),
        ReadError::Database(error) => unavailable(error),
    }
}

/// Runs a results request's reads in one heavy-read turn; 429, as a query's, when none comes free in time.
async fn in_turn(state: &AppState, read: impl std::future::Future<Output = Response>) -> Response {
    state
        .reads
        .run(read)
        .await
        .unwrap_or_else(|_| crate::query::Failure::Busy.into_response())
}

/// The uuids of the survey's archived responses.
async fn archived(
    db: &toasty::Db,
    project: uuid::Uuid,
    survey: uuid::Uuid,
) -> toasty::Result<HashSet<uuid::Uuid>> {
    let mut binds = Binds::new(project);
    binds.uuid(survey);
    let rows = binds.query(db, ARCHIVED, &[Type::Bytes]).await?;
    Ok(rows.iter().map(|row| row.uuid(0)).collect())
}

const ARCHIVED: &str =
    "SELECT response_uuid FROM survey_archived_responses WHERE project_id = ?1 AND survey_id = ?2";

/// `{stats, rates}` of `scope` from its counts and response rows, archived ones left out when it asks.
async fn scope_stats(
    db: &toasty::Db,
    project: uuid::Uuid,
    scope: &Scope,
) -> Result<Value, ReadError> {
    let shown = scope.tally(db, project, false).await?;
    let dismissed = scope.tally(db, project, true).await?;
    let both = scope.both(db, project).await?;
    let mut responses = scope.responses(db, project, true, false).await?;
    if scope.exclude_archived
        && let Some(survey) = scope.survey
    {
        responses.without(&archived(db, project, survey).await?);
    }
    Ok(results::stats(shown, dismissed, both, &responses))
}

async fn stats(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let survey = match find(&state, &project, &id).await {
        Ok(survey) => survey,
        Err(response) => return response,
    };
    let params = params(query);
    let now = now_ms();
    let (date_from, date_to) = match window(&params, ["date_from", "date_to"], now) {
        Ok(window) => window,
        Err(response) => return *response,
    };
    let start = survey.start_date_ms.unwrap_or(survey.created_at_ms);
    let from = date_from.map_or(start, |from| from.max(start));
    let to = match (date_to, survey.end_date_ms) {
        (Some(to), Some(end)) => to.min(end),
        (to, end) => to.or(end).unwrap_or(i64::MAX),
    };
    let scope = Scope {
        survey: Some(survey.id),
        from_ms: from,
        to_ms: to,
        exclude_archived: truthy(&params, "exclude_archived") == Some(true),
    };
    let per_question =
        (truthy(&params, "include_per_question_stats") == Some(true)).then(|| Scope {
            survey: Some(survey.id),
            from_ms: date_from.unwrap_or(start),
            to_ms: date_to.unwrap_or_else(|| survey.end_date_ms.unwrap_or(now)),
            exclude_archived: false,
        });
    in_turn(&state, async {
        let mut answer = if from > to {
            results::stats(
                Default::default(),
                Default::default(),
                0,
                &results::Responses::new(Vec::new()),
            )
        } else {
            match scope_stats(&state.db, project.id, &scope).await {
                Ok(answer) => answer,
                Err(error) => return read_failed(error, "date_from and date_to"),
            }
        };
        answer["survey_id"] = json!(survey.id);
        answer["start_date"] = json!(iso(from));
        answer["end_date"] = json!(iso(if to == i64::MAX { now } else { to }));
        if let Some(scope) = per_question {
            let questions: Vec<Value> = serde_json::from_str(&survey.questions).unwrap_or_default();
            let responses = if scope.from_ms > scope.to_ms {
                results::Responses::new(Vec::new())
            } else {
                match scope.responses(&state.db, project.id, false, true).await {
                    Ok(responses) => responses,
                    Err(error) => return read_failed(error, "date_from and date_to"),
                }
            };
            answer["per_question_stats"] = Value::from(results::per_question(
                &results::questions(&questions),
                &responses,
            ));
        }
        Json(answer).into_response()
    })
    .await
}

async fn global_stats(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let params = params(query);
    let (from, to) = match window(&params, ["date_from", "date_to"], now_ms()) {
        Ok(window) => window,
        Err(response) => return *response,
    };
    let mut db = state.db.clone();
    match count(&mut db, project.id, " AND NOT archived").await {
        Ok(0) => {
            return Json(json!({ "stats": {}, "rates": results::zero_rates() })).into_response();
        }
        Ok(_) => {}
        Err(error) => return unavailable(error),
    }
    let scope = Scope {
        survey: None,
        from_ms: from.unwrap_or(i64::MIN),
        to_ms: to.unwrap_or(i64::MAX),
        exclude_archived: false,
    };
    in_turn(&state, async {
        match scope_stats(&state.db, project.id, &scope).await {
            Ok(answer) => Json(answer).into_response(),
            Err(error) => read_failed(error, "date_from and date_to"),
        }
    })
    .await
}

/// The page's `extra`, from each row's event by its key.
async fn extras(
    db: &toasty::Db,
    project: uuid::Uuid,
    uuids: &[uuid::Uuid],
) -> toasty::Result<HashMap<uuid::Uuid, Row>> {
    let mut found = HashMap::new();
    for chunk in uuids.chunks(100) {
        let mut binds = Binds::new(project);
        let marks: Vec<String> = chunk.iter().map(|uuid| binds.uuid(*uuid)).collect();
        let sql = extras_sql(&marks);
        let mut columns = vec![Type::Bytes];
        columns.extend(EXTRA.iter().map(|_| Type::String));
        for row in binds.query(db, &sql, &columns).await? {
            found.insert(row.uuid(0), row);
        }
    }
    Ok(found)
}

/// The `extra` properties of the events whose uuids are the placeholders `marks`, by the events' key.
fn extras_sql(marks: &[String]) -> String {
    let field = |key: &str| {
        format!("substr(CAST(json_extract(properties, '$.\"{key}\"') AS TEXT), 1, {MAX_EXTRA})")
    };
    let fields: Vec<String> = EXTRA.iter().map(|(_, key)| field(key)).collect();
    format!(
        "SELECT uuid, {} FROM events WHERE uuid IN ({}) AND project_id = ?1",
        fields.join(", "),
        marks.join(", ")
    )
}

/// Characters of each `extra` property a response answers; a longer one is cut.
pub const MAX_EXTRA: usize = 1_024;
/// Responses whose `extra` and persons are read at once.
const EXTRAS_CHUNK: usize = 100;

/// The response's `extra` keys and the event properties they come from; `session_id` first.
const EXTRA: [(&str, &str); 8] = [
    ("session_id", "$session_id"),
    ("device_type", "$device_type"),
    ("browser", "$browser"),
    ("os", "$os"),
    ("geoip_country_code", "$geoip_country_code"),
    ("geoip_country_name", "$geoip_country_name"),
    ("geoip_city_name", "$geoip_city_name"),
    ("current_url", "$current_url"),
];

/// The name keys of the page's persons, as [`crate::api::display_name`] reads them, by person id.
async fn person_names(
    db: &toasty::Db,
    project: uuid::Uuid,
    persons: &[uuid::Uuid],
) -> toasty::Result<HashMap<uuid::Uuid, Map<String, Value>>> {
    let mut named = HashMap::new();
    for chunk in persons.chunks(100) {
        let mut binds = Binds::new(project);
        let marks: Vec<String> = chunk.iter().map(|id| binds.uuid(*id)).collect();
        let mut columns = vec![Type::Bytes];
        columns.extend(NAME_KEYS.iter().map(|_| Type::String));
        for row in binds.query(db, &names_sql(&marks), &columns).await? {
            let keys = NAME_KEYS
                .iter()
                .enumerate()
                .filter_map(|(at, key)| {
                    Some(((*key).to_owned(), Value::from(row.optional_text(at + 1)?)))
                })
                .collect();
            named.insert(row.uuid(0), keys);
        }
    }
    Ok(named)
}

/// The person properties a name is read from.
const NAME_KEYS: [&str; 3] = ["email", "name", "username"];

/// The text name keys of the persons whose ids are the placeholders `marks`.
fn names_sql(marks: &[String]) -> String {
    let fields: Vec<String> = NAME_KEYS
        .iter()
        .map(|key| {
            format!(
                "CASE WHEN json_type(properties, '$.{key}') = 'text' THEN json_extract(properties, '$.{key}') END"
            )
        })
        .collect();
    format!(
        "SELECT id, {} FROM people WHERE id IN ({}) AND project_id = ?1",
        fields.join(", "),
        marks.join(", ")
    )
}

async fn responses(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let survey = match find(&state, &project, &id).await {
        Ok(survey) => survey,
        Err(response) => return response,
    };
    let params = params(query);
    let (limit, offset) = match (
        whole(&params, "limit", DEFAULT_LIMIT, 1, MAX_RESPONSES_PAGE),
        whole(&params, "offset", 0, 0, results::MAX_RESULT_EVENTS),
    ) {
        (Ok(limit), Ok(offset)) => (limit, offset),
        (Err(response), _) | (_, Err(response)) => return *response,
    };
    let now = now_ms();
    let (since, until) = match window(&params, ["since", "until"], now) {
        Ok(window) => window,
        Err(response) => return *response,
    };
    let question = params
        .get("question_id")
        .filter(|id| !id.is_empty())
        .cloned();
    let mut scores = [None, None];
    for (at, key) in ["score_gte", "score_lte"].iter().enumerate() {
        if let Some(text) = params.get(*key).filter(|text| !text.is_empty()) {
            if question.is_none() {
                return invalid(
                    Some(key),
                    "invalid_input",
                    "score_lte and score_gte require question_id to be specified",
                );
            }
            match text.trim().parse::<f64>() {
                Ok(score) if score.is_finite() => scores[at] = Some(score),
                _ => return invalid(Some(key), "invalid_input", "A valid number is required."),
            }
        }
    }
    let scope = Scope {
        survey: Some(survey.id),
        from_ms: since.unwrap_or(survey.start_date_ms.unwrap_or(survey.created_at_ms)),
        to_ms: until.unwrap_or_else(|| survey.end_date_ms.unwrap_or(now)),
        exclude_archived: truthy(&params, "exclude_archived") == Some(true),
    };
    let stored: Vec<Value> = serde_json::from_str(&survey.questions).unwrap_or_default();
    let questions = results::questions(&stored);
    let filters = Filters {
        question,
        score_gte: scores[0],
        score_lte: scores[1],
    };
    in_turn(&state, async {
        let (rows, has_more) = if scope.from_ms > scope.to_ms {
            (Vec::new(), false)
        } else {
            let mut responses = match scope.responses(&state.db, project.id, true, true).await {
                Ok(responses) => responses,
                Err(error) => return read_failed(error, "since and until"),
            };
            if scope.exclude_archived {
                match archived(&state.db, project.id, survey.id).await {
                    Ok(archived) => responses.without(&archived),
                    Err(error) => return unavailable(error),
                }
            }
            results::responses(&questions, &responses, &filters, offset, limit)
        };
        let by_index: HashMap<usize, &results::Question> = questions
            .iter()
            .map(|question| (question.index, question))
            .collect();
        let mut page = Page::new();
        'chunks: for chunk in rows.chunks(EXTRAS_CHUNK) {
            let uuids: Vec<uuid::Uuid> = chunk.iter().map(|row| row.uuid).collect();
            let extras = match extras(&state.db, project.id, &uuids).await {
                Ok(extras) => extras,
                Err(error) => return unavailable(error),
            };
            let persons: Vec<uuid::Uuid> = chunk
                .iter()
                .filter_map(|row| row.person)
                .collect::<HashSet<_>>()
                .into_iter()
                .collect();
            let persons = match person_names(&state.db, project.id, &persons).await {
                Ok(persons) => persons,
                Err(error) => return unavailable(error),
            };
            for row in chunk {
                let extra = extras.get(&row.uuid);
                let property = |at: usize| extra.and_then(|extra| extra.optional_text(at + 1));
                let mut details: Map<String, Value> = EXTRA[1..]
                    .iter()
                    .enumerate()
                    .map(|(at, (name, _))| ((*name).to_owned(), json!(property(at + 1))))
                    .collect();
                details.insert("iteration".into(), json!(row.iteration));
                let answers: Vec<Value> = row
                    .answers
                    .iter()
                    .filter_map(|(index, answer)| {
                        let question = by_index.get(index)?;
                        Some(json!({
                            "question_id": question.id,
                            "question_index": question.index,
                            "question_text": question.text,
                            "question_type": question.kind,
                            "answer": answer.json(),
                        }))
                    })
                    .collect();
                let row = json!({
                    "uuid": row.uuid,
                    "distinct_id": row.distinct_id,
                    "person": row.person.and_then(|id| {
                        let keys = persons.get(&id)?;
                        Some(json!({ "id": id, "name": crate::api::display_name(keys, &row.distinct_id) }))
                    }),
                    "session_id": property(0),
                    "submitted_at": iso(row.submitted_at),
                    "outcome": row.outcome,
                    "answers": answers,
                    "extra": details,
                });
                if !page.push(&row.to_string()) {
                    break 'chunks;
                }
            }
        }
        let url = |offset: usize| {
            let mut next = params.clone();
            next.insert("limit".into(), limit.to_string());
            next.insert("offset".into(), offset.to_string());
            let query: String = form_urlencoded::Serializer::new(String::new())
                .extend_pairs(&next)
                .finish();
            format!(
                "/api/projects/{}/surveys/{}/responses/?{query}",
                project.number, survey.id
            )
        };
        let (taken, more) = (page.taken, has_more || page.taken < rows.len());
        page.answer(json!({
            "has_more": more,
            "limit": limit,
            "offset": offset,
            "next": more.then(|| url(offset + taken)),
            "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
        }))
    })
    .await
}

/// `{survey_id: submissions}`: PostHog's count of the submissions with a response since the project's first launch,
/// of every survey or the `survey_ids` named, by each submission's latest response.
async fn responses_count(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    RawQuery(query): RawQuery,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let params = params(query);
    let mut binds = Binds::new(project.id);
    let scope = match params
        .get("survey_ids")
        .filter(|ids| !ids.trim().is_empty())
    {
        None => String::new(),
        Some(ids) => {
            let ids: Vec<uuid::Uuid> = ids
                .split(',')
                .filter_map(|id| uuid::Uuid::parse_str(id.trim()).ok())
                .collect();
            if ids.len() > MAX_IDS {
                return invalid(
                    Some("survey_ids"),
                    "invalid_input",
                    format!(
                        "survey_ids names at most {MAX_IDS} surveys; this one names {}.",
                        ids.len()
                    ),
                );
            }
            if ids.is_empty() {
                return Json(json!({})).into_response();
            }
            let marks: Vec<String> = ids.iter().map(|id| binds.uuid(*id)).collect();
            format!(" AND s.survey_id IN ({})", marks.join(", "))
        }
    };
    let archived = if truthy(&params, "exclude_archived") == Some(true) {
        " AND NOT EXISTS (SELECT 1 FROM survey_archived_responses a WHERE a.project_id = ?1 \
         AND a.survey_id = s.survey_id AND a.response_uuid = s.latest_uuid)"
    } else {
        ""
    };
    in_turn(&state, async {
        match binds
            .query(
                &state.db,
                &counted(&scope, archived),
                &[Type::Bytes, Type::I64],
            )
            .await
        {
            Ok(rows) => Json(Value::Object(
                rows.iter()
                    .map(|row| (row.uuid(0).to_string(), Value::from(row.int(1))))
                    .collect(),
            ))
            .into_response(),
            Err(error) => unavailable(error),
        }
    })
    .await
}

/// Submissions per survey whose latest response came since the project's first launch, `scope` and `archived` added.
fn counted(scope: &str, archived: &str) -> String {
    format!(
        "SELECT s.survey_id, count(*) FROM survey_submissions s WHERE s.project_id = ?1 \
         AND s.latest_ms >= (SELECT min(start_date_ms) FROM surveys WHERE project_id = ?1){scope}{archived} \
         GROUP BY s.survey_id"
    )
}

/// `GET /:id/archived-response-uuids/`: the uuids of the survey's archived responses, as PostHog's.
async fn archived_responses(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let survey = match find(&state, &project, &id).await {
        Ok(survey) => survey,
        Err(response) => return response,
    };
    match archived(&state.db, project.id, survey.id).await {
        Ok(uuids) => {
            let mut uuids: Vec<String> = uuids.iter().map(uuid::Uuid::to_string).collect();
            uuids.sort();
            Json(uuids).into_response()
        }
        Err(error) => unavailable(error),
    }
}

/// Archives response `?3` of survey `?2` at `?4`.
const ARCHIVE: &str = "INSERT INTO survey_archived_responses (project_id, survey_id, response_uuid, archived_at_ms) \
     VALUES (?1, ?2, ?3, ?4) ON CONFLICT DO NOTHING";
const UNARCHIVE: &str = "DELETE FROM survey_archived_responses WHERE project_id = ?1 AND survey_id = ?2 AND response_uuid = ?3";
/// How many responses survey `?2` has archived, and whether `?3` is one.
const ARCHIVED_COUNT: &str = "SELECT count(*), max(response_uuid = ?3) FROM survey_archived_responses \
     WHERE project_id = ?1 AND survey_id = ?2";

/// `POST /:id/responses/:uuid/archive/` and `unarchive/`: PostHog's body, the bare `200`.
async fn archive_response(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id, response, action)): Path<(String, String, String, String)>,
) -> Response {
    let archive = match action.as_str() {
        "archive" => true,
        "unarchive" => false,
        _ => return not_found(),
    };
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let survey = match find(&state, &project, &id).await {
        Ok(survey) => survey,
        Err(response) => return response,
    };
    let Ok(response) = uuid::Uuid::parse_str(&response) else {
        return (
            StatusCode::BAD_REQUEST,
            Json(json!({ "detail": "Invalid UUID format" })),
        )
            .into_response();
    };
    let written: Written<()> = transaction!(state, |tx| async {
        let mut binds = Binds::new(project.id);
        binds.uuid(survey.id);
        binds.uuid(response);
        if !archive {
            binds.execute_on(tx, UNARCHIVE).await?;
            return Ok(());
        }
        let rows = binds
            .clone()
            .query_on(tx, ARCHIVED_COUNT, &[Type::I64, Type::Bool])
            .await?;
        let (archived, already) = rows
            .first()
            .map_or((0, false), |row| (row.int(0), row.flag(1)));
        if already {
            return Ok(());
        }
        if archived >= MAX_ARCHIVED as i64 {
            return Err(Failure::Answer(invalid(
                None,
                "invalid_input",
                format!(
                    "A survey keeps at most {MAX_ARCHIVED} archived responses: unarchive one first."
                ),
            )));
        }
        binds.int(now_ms());
        binds.execute_on(tx, ARCHIVE).await?;
        Ok(())
    });
    match written {
        Ok(()) => Json(json!(200)).into_response(),
        Err(failure) => failure.respond(),
    }
}

/// The project's survey ids, oldest first.
const LABELLED: &str = "SELECT id FROM surveys WHERE project_id = ?1 ORDER BY created_at_ms, id";

/// `text` whole up to [`MAX_LABEL`] bytes, else cut there with `…`.
fn label(text: &str) -> String {
    if text.len() <= MAX_LABEL {
        return text.to_owned();
    }
    format!("{}…", super::cut(text, MAX_LABEL - '…'.len_utf8()))
}

/// `GET /question_labels/`: each question with an id of the project's surveys, its text cut at [`MAX_LABEL`] bytes,
/// read [`LABELS_CHUNK`] surveys at a time.
async fn question_labels(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let ids = match Binds::new(project.id)
        .query(&state.db, LABELLED, &[Type::Bytes])
        .await
    {
        Ok(rows) => rows.iter().map(|row| row.uuid(0)).collect::<Vec<_>>(),
        Err(error) => return unavailable(error),
    };
    let mut labels = Vec::new();
    for chunk in ids.chunks(LABELS_CHUNK) {
        let surveys = match by_ids(&state.db, project.id, chunk).await {
            Ok(surveys) => surveys,
            Err(error) => return unavailable(error),
        };
        let order: HashMap<uuid::Uuid, usize> =
            chunk.iter().enumerate().map(|(at, id)| (*id, at)).collect();
        let mut surveys = surveys;
        surveys.sort_by_key(|survey| order.get(&survey.id).copied());
        for survey in surveys {
            for (index, question) in objects(&survey.questions).iter().enumerate() {
                let Some(id) = question
                    .get("id")
                    .and_then(Value::as_str)
                    .filter(|id| !id.is_empty())
                else {
                    continue;
                };
                let text = question
                    .get("question")
                    .and_then(Value::as_str)
                    .unwrap_or_default();
                labels.push(json!({
                    "question_id": id,
                    "question_text": label(text),
                    "question_index": index,
                    "survey_id": survey.id.to_string(),
                    "survey_name": survey.name,
                }));
            }
        }
    }
    Json(json!({ "labels": labels })).into_response()
}

/// Oxtrail keeps no activity log: an empty page.
async fn activity(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
) -> Response {
    match find_project(&state, &project).await {
        Ok(_) => Json(json!({ "results": [], "next": null, "previous": null })).into_response(),
        Err(response) => response,
    }
}

async fn survey_activity(
    user: CurrentUser,
    state: State<AppState>,
    Path((project, _)): Path<(String, String)>,
) -> Response {
    activity(user, state, Path(project)).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn free_names_follow_posthog() {
        let taken: HashSet<String> = ["Feedback".into(), "Feedback (2)".into()].into();
        assert_eq!(
            free_name_hint("Feedback", &taken),
            "Use a different name, such as \"Feedback (3)\"."
        );
        assert_eq!(
            free_name_hint(&"x".repeat(400), &taken),
            "Use a different name."
        );
    }

    #[test]
    fn a_page_holds_its_bound_and_not_one_byte_more() {
        let mut page = Page::new();
        assert!(
            page.push(&"x".repeat(MAX_PAGE_BYTES + 1)),
            "the first item is always written"
        );
        assert!(!page.push("1"));
        let mut page = Page::new();
        assert!(page.push(&"x".repeat(MAX_PAGE_BYTES - 2)));
        assert!(page.push("2"), "with its comma, exactly the bound");
        assert!(!page.push("3"));
        page.skip();
        assert_eq!(page.taken, 3);
        let mut page = Page::new();
        assert!(page.push(&"x".repeat(MAX_PAGE_BYTES - 1)));
        assert!(!page.push("2"), "one byte past");
        let answer = Page::new().answer(json!({ "count": 0 }));
        assert_eq!(answer.status(), StatusCode::OK);
    }

    /// Every statement of the API reads by an index; `cargo test plans -- --nocapture` prints them.
    #[tokio::test]
    async fn statements_read_by_index() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::now_v7();
        let keyed = || {
            let mut binds = Binds::new(project);
            binds.uuid(project);
            binds
        };
        let survey = Survey {
            project_id: project,
            id: project,
            name: "n".into(),
            description: String::new(),
            kind: "popover".into(),
            questions: "[]".into(),
            conditions: None,
            appearance: None,
            schedule: None,
            start_date_ms: None,
            end_date_ms: None,
            archived: false,
            responses_limit: None,
            enable_partial_responses: None,
            translations: None,
            base_language: None,
            created_by: None,
            created_at_ms: 0,
            updated_at_ms: 0,
            submissions: None,
        };
        let (columns, update) = columns(&survey);
        let set: Vec<String> = columns
            .iter()
            .map(|(name, mark)| format!("{name} = {mark}"))
            .collect();
        let mut statements = vec![
            ("one survey", format!("{SELECT}{BY_KEY}"), keyed()),
            ("the list", LISTED.into(), {
                let mut binds = Binds::new(project);
                binds.flag(true);
                binds
            }),
            ("a list page", format!("{SELECT}{BY_KEY} UNION ALL {SELECT}{BY_KEY}"), keyed()),
            ("names", "SELECT id, name FROM surveys WHERE project_id = ?1".to_owned(), Binds::new(project)),
            (
                "running count",
                "SELECT count(*) FROM surveys WHERE project_id = ?1 AND NOT archived AND start_date_ms IS NOT NULL \
                 AND end_date_ms IS NULL"
                    .to_owned(),
                Binds::new(project),
            ),
            ("save", format!("UPDATE surveys SET {} WHERE project_id = ?1 AND id = ?2", set.join(", ")), update),
            ("responded", responded(), keyed()),
            ("served bytes", SERVED_BYTES.into(), keyed()),
            ("responses count", counted("", ""), Binds::new(project)),
            (
                "responses count of ids, archived left out",
                counted(
                    " AND s.survey_id IN (?2)",
                    " AND NOT EXISTS (SELECT 1 FROM survey_archived_responses a WHERE a.project_id = ?1 \
                     AND a.survey_id = s.survey_id AND a.response_uuid = s.latest_uuid)",
                ),
                keyed(),
            ),
            ("extra", extras_sql(&["?2".into()]), keyed()),
            ("person names", names_sql(&["?2".into()]), keyed()),
            ("archived", ARCHIVED.into(), keyed()),
            ("question labels", LABELLED.into(), Binds::new(project)),
            ("running surveys", super::super::public::RUNNING.into(), Binds::new(project)),
            ("named", super::super::NAMED.into(), {
                let mut binds = keyed();
                binds.flag(true);
                binds
            }),
            ("counted", super::super::COUNTED.into(), {
                let mut binds = keyed();
                binds.int(1);
                binds
            }),
            ("latest response", super::super::latest_sql(1), {
                let mut binds = keyed();
                binds.text("s");
                binds.int(0);
                binds.uuid(project);
                binds
            }),
            ("sent", super::super::sent_sql(1), {
                let mut binds = keyed();
                binds.text("s");
                binds
            }),
            ("delete survey", "DELETE FROM surveys WHERE project_id = ?1 AND id = ?2".into(), keyed()),
            ("limit reached", super::super::ENDED.into(), {
                let mut binds = keyed();
                binds.int(0);
                binds
            }),
        ];
        for (table, index) in SURVEY_ROWS {
            statements.push((
                "delete rows",
                rows_of(table, index, &format!(" LIMIT {DELETE_STEP}")),
                keyed(),
            ));
            statements.push(("delete the last rows", rows_of(table, index, ""), keyed()));
        }
        for (archive, at) in [(ARCHIVE, Some(0)), (UNARCHIVE, None)] {
            let mut binds = keyed();
            binds.uuid(project);
            if let Some(at) = at {
                binds.int(at);
            }
            statements.push(("archive", archive.into(), binds));
        }
        let mut binds = keyed();
        binds.uuid(project);
        statements.push(("archived count", ARCHIVED_COUNT.into(), binds));
        for survey in [Some(project), None] {
            let scope = Scope {
                survey,
                from_ms: 0,
                to_ms: 1,
                exclude_archived: true,
            };
            for dismissed in [false, true] {
                let (sql, binds) = scope.tally_statement(project, dismissed);
                statements.push(("tally", sql, binds));
            }
            let (sql, binds) = scope.both_statement(project);
            statements.push(("dismissed and responded", sql, binds));
            for (sql, binds) in scope.response_statements(project, true, true) {
                statements.push(("responses", sql, binds));
            }
        }
        for (name, sql, binds) in statements {
            let plan = binds.plan(&db, &sql).await;
            println!("{name}: {sql}\n  {}", plan.join("\n  "));
            let scans = |step: &String| {
                step.starts_with("SCAN")
                    && step != "SCAN CONSTANT ROW"
                    && !step.starts_with("SCAN (subquery")
            };
            assert!(!plan.iter().any(scans), "{name}: {plan:?}");
            assert!(
                !plan
                    .iter()
                    .any(|step| step.contains("sqlite_autoindex_survey_events_1")),
                "{name}: {plan:?}"
            );
        }
    }
}
