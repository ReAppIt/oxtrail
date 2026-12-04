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

use super::results::{self, Filters, ReadError, Reading};
use super::validate::{self, DEFAULT_LANGUAGE, Refusal};
use super::{MAX_RUNNING, MAX_SURVEY_BYTES, MAX_SURVEYS};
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
    invalid(Some(refusal.attr), refusal.code, refusal.detail)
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
     created_at_ms, updated_at_ms FROM surveys";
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
    }
}

/// What the list filters by, newest first, by `index_surveys_by_project_id_and_created_at_ms`.
const LISTED: &str = "SELECT id, name, description, type, start_date_ms, end_date_ms, archived, created_by, \
     octet_length(questions) + coalesce(octet_length(conditions), 0) + coalesce(octet_length(appearance), 0) \
     + coalesce(octet_length(translations), 0) FROM surveys WHERE project_id = ?1 ORDER BY created_at_ms DESC, id DESC";
const LISTED_COLUMNS: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::String,
    Type::String,
    Type::I64,
    Type::I64,
    Type::Bool,
    Type::Bytes,
    Type::I64,
];
/// Bytes of a survey's answer in the list beyond its texts and JSON fields.
const LISTED_OVERHEAD: usize = 2_048;
/// Surveys of a list page read and written into the answer at once, so a page never holds all its surveys twice.
const PAGE_CHUNK: usize = 50;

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
    /// Bytes of its stored JSON fields, to size the answer once.
    json_bytes: usize,
}

async fn listed(db: &toasty::Db, project: uuid::Uuid) -> toasty::Result<Vec<Listed>> {
    let rows = Binds::new(project)
        .query(db, LISTED, LISTED_COLUMNS)
        .await?;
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
            json_bytes: usize::try_from(row.int(8)).unwrap_or(0),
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
    let mut db = state.db.clone();
    let (surveys, users) = match (listed(&state.db, project.id).await, users(&mut db).await) {
        (Ok(surveys), Ok(users)) => (surveys, users),
        (Err(error), _) | (_, Err(error)) => return unavailable(error),
    };
    let search = params.get("search").map(|search| search.to_lowercase());
    let ids: Option<HashSet<String>> = params
        .get("ids")
        .map(|ids| ids.split(',').map(|id| id.trim().to_lowercase()).collect());
    let creators: Option<HashSet<String>> = params
        .get("created_by")
        .map(|ids| ids.split(',').map(|id| id.trim().to_lowercase()).collect());
    let kept: Vec<(uuid::Uuid, usize)> = surveys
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
        .map(|survey| {
            let texts = survey.name.len() + survey.description.len();
            (survey.id, texts + survey.json_bytes + LISTED_OVERHEAD)
        })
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
    let mut answer = json!({
        "count": count,
        "next": (offset.saturating_add(limit) < count).then(|| url(offset + limit)),
        "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
    })
    .to_string();
    let (page, sizes): (Vec<uuid::Uuid>, Vec<usize>) =
        kept.into_iter().skip(offset).take(limit).unzip();
    // Sized once: a doubling buffer of a 64 MB page would briefly hold three times that.
    answer.reserve(sizes.iter().sum::<usize>() + 16);
    answer.pop();
    answer.push_str(r#","results":["#);
    let mut first = true;
    for chunk in page.chunks(PAGE_CHUNK) {
        let mut found: HashMap<uuid::Uuid, Survey> =
            match by_ids(&state.db, project.id, chunk).await {
                Ok(found) => found
                    .into_iter()
                    .map(|survey| (survey.id, survey))
                    .collect(),
                Err(error) => return unavailable(error),
            };
        // A survey deleted since the filters read it is left out.
        for survey in chunk.iter().filter_map(|id| found.remove(id)) {
            if !first {
                answer.push(',');
            }
            first = false;
            answer.push_str(&survey_json(&survey, &users).to_string());
        }
    }
    answer.push_str("]}");
    ([(header::CONTENT_TYPE, "application/json")], answer).into_response()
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

/// Refuses a survey that would start being served when [`MAX_RUNNING`] already are.
async fn room_to_run(
    executor: &mut dyn toasty::Executor,
    before: Option<&Survey>,
    after: &Survey,
) -> Written<()> {
    if !served(after) || before.is_some_and(served) {
        return Ok(());
    }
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
    Ok(())
}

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
    let survey = Survey {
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
    };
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

/// Deletes a survey's `survey_events` rows; `limit` such as ` LIMIT 5000`.
fn rows_of(limit: &str) -> String {
    format!(
        "DELETE FROM survey_events WHERE rowid IN (SELECT rowid FROM survey_events INDEXED BY {EVENTS_INDEX} \
         WHERE project_id = ?1 AND survey_id = ?2{limit})"
    )
}

/// Deletes the survey's `survey_events` rows [`DELETE_STEP`] a transaction, so the writer keeps its turns, then the
/// survey with the rows that arrived meanwhile; a delete cut short leaves the survey with fewer rows.
async fn remove(state: AppState, project: uuid::Uuid, id: uuid::Uuid) -> Response {
    match one(&mut state.db.clone(), project, id).await {
        Ok(Some(_)) => {}
        Ok(None) => return not_found(),
        Err(error) => return unavailable(error),
    }
    let step = rows_of(&format!(" LIMIT {DELETE_STEP}"));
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
    let written: Written<Survey> = transaction!(state, |tx| async {
        let Some(survey) = one(tx, project, id).await? else {
            return Err(Failure::Answer(not_found()));
        };
        for sql in [
            rows_of(""),
            "DELETE FROM surveys WHERE project_id = ?1 AND id = ?2".into(),
        ] {
            let mut binds = Binds::new(project);
            binds.uuid(id);
            binds.execute_on(tx, &sql).await?;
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
            "This range holds more than {} survey events; ask for a shorter one with {keys}.",
            results::MAX_RESULT_EVENTS
        ),
    )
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
    let (from, to) = match window(&params, ["date_from", "date_to"], now) {
        Ok(window) => window,
        Err(response) => return *response,
    };
    let start = survey.start_date_ms.unwrap_or(survey.created_at_ms);
    let from = from.map_or(start, |from| from.max(start));
    let end = survey.end_date_ms.unwrap_or(now);
    let to = to.map_or(end, |to| survey.end_date_ms.map_or(to, |end| to.min(end)));
    let per_question = truthy(&params, "include_per_question_stats") == Some(true);
    let reading = Reading {
        survey: Some(survey.id),
        from_ms: from,
        to_ms: to,
        all_kinds: true,
        persons: true,
        answers: per_question,
    };
    let events = if from > to {
        Vec::new()
    } else {
        match reading.read(&state.db, project.id).await {
            Ok(events) => events,
            Err(ReadError::TooMany) => return too_many("date_from and date_to"),
            Err(ReadError::Database(error)) => return unavailable(error),
        }
    };
    let mut answer = results::stats(&events);
    answer["survey_id"] = json!(survey.id);
    answer["start_date"] = json!(iso(from));
    answer["end_date"] = json!(iso(to));
    if per_question {
        let questions: Vec<Value> = serde_json::from_str(&survey.questions).unwrap_or_default();
        answer["per_question_stats"] = Value::from(results::per_question(
            &results::questions(&questions),
            &events,
        ));
    }
    Json(answer).into_response()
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
    let now = now_ms();
    let (from, to) = match window(&params, ["date_from", "date_to"], now) {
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
    let reading = Reading {
        survey: None,
        from_ms: from.unwrap_or(0),
        to_ms: to.unwrap_or(now),
        all_kinds: true,
        persons: true,
        answers: false,
    };
    match reading.read(&state.db, project.id).await {
        Ok(events) => Json(results::stats(&events)).into_response(),
        Err(ReadError::TooMany) => too_many("date_from and date_to"),
        Err(ReadError::Database(error)) => unavailable(error),
    }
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
    let field = |key: &str| format!("CAST(json_extract(properties, '$.\"{key}\"') AS TEXT)");
    let fields: Vec<String> = EXTRA.iter().map(|(_, key)| field(key)).collect();
    format!(
        "SELECT uuid, {} FROM events WHERE uuid IN ({}) AND project_id = ?1",
        fields.join(", "),
        marks.join(", ")
    )
}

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
    let reading = Reading {
        survey: Some(survey.id),
        from_ms: since.unwrap_or(i64::MIN),
        to_ms: until.unwrap_or(i64::MAX),
        all_kinds: false,
        persons: false,
        answers: true,
    };
    let events = match reading.read(&state.db, project.id).await {
        Ok(events) => events,
        Err(ReadError::TooMany) => return too_many("since and until"),
        Err(ReadError::Database(error)) => return unavailable(error),
    };
    let stored: Vec<Value> = serde_json::from_str(&survey.questions).unwrap_or_default();
    let questions = results::questions(&stored);
    let filters = Filters {
        question,
        score_gte: scores[0],
        score_lte: scores[1],
    };
    let (rows, has_more) = results::responses(&questions, &events, &filters, offset, limit);
    let uuids: Vec<uuid::Uuid> = rows.iter().map(|row| row.uuid).collect();
    let extras = match extras(&state.db, project.id, &uuids).await {
        Ok(extras) => extras,
        Err(error) => return unavailable(error),
    };
    let by_index: HashMap<usize, &results::Question> = questions
        .iter()
        .map(|question| (question.index, question))
        .collect();
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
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
            json!({
                "uuid": row.uuid,
                "distinct_id": row.distinct_id,
                "session_id": property(0),
                "submitted_at": iso(row.submitted_at),
                "outcome": row.outcome,
                "answers": answers,
                "extra": details,
            })
        })
        .collect();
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
    Json(json!({
        "results": results,
        "has_more": has_more,
        "limit": limit,
        "offset": offset,
        "next": has_more.then(|| url(offset + limit)),
        "previous": (offset > 0).then(|| url(offset.saturating_sub(limit))),
    }))
    .into_response()
}

/// `{survey_id: submissions with a response}`, for the project's surveys not archived or the `survey_ids` named.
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
        None => " AND NOT s.archived".to_owned(),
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
            format!(" AND s.id IN ({})", marks.join(", "))
        }
    };
    match binds
        .query(&state.db, &counted(&scope), &[Type::Bytes, Type::I64])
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
}

/// Submissions with a response per survey, of the surveys `scope` keeps.
fn counted(scope: &str) -> String {
    let branch = |kind: &str, partial: &str| {
        format!(
            "SELECT e.survey_id, e.submission FROM surveys s JOIN survey_events e INDEXED BY {EVENTS_INDEX} \
             ON e.project_id = s.project_id AND e.survey_id = s.id AND e.kind = '{kind}' \
             WHERE s.project_id = ?1{scope}{partial}"
        )
    };
    format!(
        "SELECT survey_id, count(DISTINCT submission) FROM ({} UNION ALL {} UNION ALL {}) GROUP BY survey_id",
        branch("sent", ""),
        branch("dismissed", " AND e.partially_completed"),
        branch("abandoned", " AND e.partially_completed"),
    )
}

/// Archiving single responses comes with the dashboard round; until then none is archived.
async fn archived_responses(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match find(&state, &project, &id).await {
        Ok(_) => Json(json!([])).into_response(),
        Err(response) => response,
    }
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
        };
        let (columns, update) = columns(&survey);
        let set: Vec<String> = columns
            .iter()
            .map(|(name, mark)| format!("{name} = {mark}"))
            .collect();
        let mut statements = vec![
            ("one survey", format!("{SELECT}{BY_KEY}"), keyed()),
            ("the list", LISTED.into(), Binds::new(project)),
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
            ("delete rows", rows_of(&format!(" LIMIT {DELETE_STEP}")), keyed()),
            ("delete the last rows", rows_of(""), keyed()),
            ("responded", responded(), keyed()),
            ("responses count", counted(" AND NOT s.archived"), Binds::new(project)),
            ("responses count of ids", counted(" AND s.id IN (?2)"), keyed()),
            ("extra", extras_sql(&["?2".into()]), keyed()),
            ("running surveys", super::super::public::RUNNING.into(), Binds::new(project)),
            ("limit of", super::super::LIMIT_OF.into(), keyed()),
            ("sent", super::super::SENT.into(), keyed()),
            ("delete survey", "DELETE FROM surveys WHERE project_id = ?1 AND id = ?2".into(), keyed()),
            ("limit reached", super::super::ENDED.into(), {
                let mut binds = keyed();
                binds.int(0);
                binds
            }),
        ];
        for reading in [
            Reading {
                survey: Some(project),
                from_ms: 0,
                to_ms: 1,
                all_kinds: true,
                persons: true,
                answers: true,
            },
            Reading {
                survey: None,
                from_ms: 0,
                to_ms: 1,
                all_kinds: true,
                persons: true,
                answers: false,
            },
        ] {
            let (sql, binds) = reading.statement(project);
            statements.push(("results", sql, binds));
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
