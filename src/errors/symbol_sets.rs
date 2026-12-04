//! Symbol sets as PostHog's CLI uploads them and its API lists them (docs/compat/errors.md §5): rows in the
//! database, bytes in files under the data directory, uploaded to a URL Oxtrail hands out.

use std::collections::{HashMap, HashSet};

use axum::body::{Body, HttpBody};
use axum::extract::{DefaultBodyLimit, FromRequest, Multipart, Path, Query, Request, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, header};
use axum::response::{IntoResponse, Response};
use axum::routing::{get, post};
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use super::container;
use super::releases::release_json;
use super::symbols::{MAX_SET_BYTES, sha256_hex};
use crate::api::rows::{Binds, Row, iso};
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{ErrorRelease, ErrorSymbolSet, Project};

/// Entries one check or start may name, as PostHog's CLI batches its checks.
const MAX_ENTRIES: usize = 1_000;
/// An upload URL works this long, as PostHog's presigned URLs do.
const UPLOAD_FOR_MS: i64 = 300 * 1000;
/// PostHog's cap on a symbol set list's `limit`.
const MAX_LIST_LIMIT: usize = 100;
/// A chunk id longer than this is refused.
const MAX_REF_BYTES: usize = 256;
/// Room for a multipart form's own bytes around the file.
const MULTIPART_OVERHEAD: usize = 1024 * 1024;

pub fn routes() -> Router<AppState> {
    let base = "/api/projects/{project}/error_tracking/symbol_sets";
    Router::new()
        .route(&format!("{base}/"), get(list))
        .route(&format!("{base}/bulk_check_upload/"), post(check))
        .route(&format!("{base}/bulk_start_upload/"), post(start))
        .route(&format!("{base}/bulk_finish_upload/"), post(finish))
        .route(&format!("{base}/bulk_delete/"), post(bulk_delete))
        .route(
            &format!("{base}/{{id}}/"),
            get(retrieve).put(retrieve).patch(retrieve).delete(remove),
        )
        .route(&format!("{base}/{{id}}/download/"), get(download))
        .route(
            &format!("{base}/{{id}}/file/"),
            get(serve_file)
                .put(upload)
                .post(upload)
                .layer(DefaultBodyLimit::max(
                    MAX_SET_BYTES as usize + MULTIPART_OVERHEAD,
                )),
        )
}

/// PostHog's 400: `{type, code, detail, attr}`, which its CLI prints.
pub(crate) fn invalid(code: &str, detail: &str) -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "validation_error",
        code,
        detail,
        None,
    )
}

pub(crate) fn invalid_attr(code: &str, detail: &str, attr: &str) -> Response {
    error(
        StatusCode::BAD_REQUEST,
        "validation_error",
        code,
        detail,
        Some(attr),
    )
}

pub(crate) fn not_found() -> Response {
    error(
        StatusCode::NOT_FOUND,
        "invalid_request",
        "not_found",
        "Not found.",
        None,
    )
}

fn error(status: StatusCode, kind: &str, code: &str, detail: &str, attr: Option<&str>) -> Response {
    (
        status,
        Json(json!({ "type": kind, "code": code, "detail": detail, "attr": attr })),
    )
        .into_response()
}

/// A Django REST Framework page: `{count, next, previous, results}`.
pub(crate) fn page(
    base: &str,
    filters: &[(&str, String)],
    count: usize,
    limit: usize,
    offset: usize,
    results: Vec<Value>,
) -> Value {
    let link = |offset: usize| {
        let mut query = form_urlencoded::Serializer::new(String::new());
        for (key, value) in filters {
            query.append_pair(key, value);
        }
        query.append_pair("limit", &limit.to_string());
        if offset > 0 {
            query.append_pair("offset", &offset.to_string());
        }
        format!("{base}?{}", query.finish())
    };
    json!({
        "count": count,
        "next": (offset.saturating_add(limit) < count).then(|| link(offset + limit)),
        "previous": (offset > 0).then(|| link(offset.saturating_sub(limit))),
        "results": results,
    })
}

/// `scheme://host` of the request, for URLs the CLI calls back without signing in.
fn origin(state: &AppState, headers: &HeaderMap) -> String {
    let scheme = if state.https.secure(headers) {
        "https"
    } else {
        "http"
    };
    let host = headers
        .get(header::HOST)
        .and_then(|value| value.to_str().ok())
        .filter(|host| {
            !host.is_empty()
                && host
                    .chars()
                    .all(|c| c.is_ascii_alphanumeric() || "-.:[]".contains(c))
        })
        .unwrap_or("localhost");
    format!("{scheme}://{host}")
}

fn file_url(
    state: &AppState,
    headers: &HeaderMap,
    project: &Project,
    set: uuid::Uuid,
    token: &str,
) -> String {
    format!(
        "{}/api/projects/{}/error_tracking/symbol_sets/{set}/file/?token={token}",
        origin(state, headers),
        project.number
    )
}

/// A symbol set in PostHog's API shape, with its bytes on disk as Oxtrail's `size`.
fn set_json(set: &ErrorSymbolSet, release: Option<&ErrorRelease>, team_id: i64) -> Value {
    json!({
        "id": set.id,
        "ref": set.reference,
        "team_id": team_id,
        "created_at": iso(set.created_at_ms),
        "last_used": set.last_used_ms.map(iso),
        "failure_reason": set.failure_reason,
        "has_uploaded_file": set.size.is_some(),
        "size": set.size,
        "release": release.map(|release| release_json(release, team_id)),
    })
}

async fn release_of(db: &toasty::Db, set: &ErrorSymbolSet) -> toasty::Result<Option<ErrorRelease>> {
    match set.release_id {
        Some(id) => {
            ErrorRelease::filter_by_id(id)
                .first()
                .exec(&mut db.clone())
                .await
        }
        None => Ok(None),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    #[serde(rename = "ref")]
    reference: Option<String>,
    search: Option<String>,
    status: Option<String>,
    order_by: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
}

const SET_COLUMNS: &str = "s.id, CAST(s.reference AS TEXT), s.release_id, CAST(s.content_hash AS TEXT), \
    CAST(s.size AS INTEGER), CAST(s.uploaded_at_ms AS INTEGER), CAST(s.failure_reason AS TEXT), \
    CAST(s.created_at_ms AS INTEGER), CAST(s.last_used_ms AS INTEGER)";
const SET_TYPES: &[Type] = &[
    Type::Bytes,
    Type::String,
    Type::Bytes,
    Type::String,
    Type::I64,
    Type::I64,
    Type::String,
    Type::I64,
    Type::I64,
];

/// The row [`SET_COLUMNS`] reads, without its upload's token.
fn set_from_row(project: uuid::Uuid, row: &Row) -> ErrorSymbolSet {
    ErrorSymbolSet {
        id: row.uuid(0),
        project_id: project,
        reference: row.text(1),
        release_id: row.optional_uuid(2),
        content_hash: row.optional_text(3),
        size: row.optional_int(4),
        uploaded_at_ms: row.optional_int(5),
        upload_length: None,
        upload_token_hash: None,
        upload_expires_ms: None,
        failure_reason: row.optional_text(6),
        created_at_ms: row.int(7),
        last_used_ms: row.optional_int(8),
        index_size: None,
    }
}

async fn list(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Query(query): Query<ListQuery>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let limit = query
        .limit
        .unwrap_or(MAX_LIST_LIMIT)
        .clamp(1, MAX_LIST_LIMIT);
    let offset = query.offset.unwrap_or(0).min(i64::MAX as usize);
    let mut binds = Binds::new(project.id);
    let mut filters: Vec<(&str, String)> = Vec::new();
    let mut sql = String::from(
        "FROM error_symbol_sets s LEFT JOIN error_releases r ON r.id = s.release_id WHERE s.project_id = ?1",
    );
    if let Some(reference) = &query.reference {
        sql += &format!(" AND s.reference = {}", binds.text(reference));
        filters.push(("ref", reference.clone()));
    }
    if let Some(search) = query
        .search
        .as_deref()
        .map(str::trim)
        .filter(|search| !search.is_empty())
    {
        let token = binds.text(&search.to_lowercase());
        sql += &format!(
            " AND (instr(lower(s.reference), {token}) > 0 OR instr(lower(coalesce(r.version, '')), {token}) > 0 \
             OR instr(lower(coalesce(r.name, '')), {token}) > 0 \
             OR instr(lower(coalesce(CAST(json_extract(r.metadata, '$.git.commit_id') AS TEXT), '')), {token}) > 0)"
        );
        filters.push(("search", search.to_owned()));
    }
    match query.status.as_deref() {
        Some("valid") => sql += " AND s.size IS NOT NULL",
        Some("invalid") => sql += " AND s.size IS NULL",
        _ => {}
    }
    if let Some(status) = &query.status {
        filters.push(("status", status.clone()));
    }
    let order_by = query.order_by.as_deref().unwrap_or("-created_at");
    let (field, descending) = match order_by.strip_prefix('-') {
        Some(field) => (field, true),
        None => (order_by, false),
    };
    let column = match field {
        "ref" => "s.reference",
        "last_used" => "s.last_used_ms",
        _ => "s.created_at_ms",
    };
    let direction = if descending { "DESC" } else { "ASC" };
    if query.order_by.is_some() {
        filters.push(("order_by", order_by.to_owned()));
    }
    let count = match binds
        .clone()
        .query(
            &state.db,
            &format!("SELECT CAST(count(*) AS INTEGER) {sql}"),
            &[Type::I64],
        )
        .await
    {
        Ok(rows) => rows.first().map_or(0, |row| row.int(0)),
        Err(error) => return unavailable(error),
    };
    let rows = match binds
        .query(
            &state.db,
            &format!(
                "SELECT {SET_COLUMNS} {sql} ORDER BY {column} {direction}, s.id {direction} LIMIT {limit} OFFSET {offset}"
            ),
            SET_TYPES,
        )
        .await
    {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let sets: Vec<ErrorSymbolSet> = rows
        .iter()
        .map(|row| set_from_row(project.id, row))
        .collect();
    let mut releases: HashMap<uuid::Uuid, ErrorRelease> = HashMap::new();
    for set in &sets {
        if let Some(id) = set.release_id
            && !releases.contains_key(&id)
        {
            match release_of(&state.db, set).await {
                Ok(Some(release)) => {
                    releases.insert(id, release);
                }
                Ok(None) => {}
                Err(error) => return unavailable(error),
            }
        }
    }
    let results = sets
        .iter()
        .map(|set| {
            set_json(
                set,
                set.release_id.and_then(|id| releases.get(&id)),
                project.number,
            )
        })
        .collect();
    let base = format!(
        "/api/projects/{}/error_tracking/symbol_sets/",
        project.number
    );
    Json(page(
        &base,
        &filters,
        usize::try_from(count).unwrap_or(0),
        limit,
        offset,
        results,
    ))
    .into_response()
}

/// The set `id` names in `project`, or the 404 to answer.
async fn find(state: &AppState, project: &Project, id: &str) -> Result<ErrorSymbolSet, Response> {
    let id = uuid::Uuid::parse_str(id).map_err(|_| not_found())?;
    let mut db = state.db.clone();
    match ErrorSymbolSet::filter_by_id(id).first().exec(&mut db).await {
        Ok(Some(set)) if set.project_id == project.id => Ok(set),
        Ok(_) => Err(not_found()),
        Err(error) => Err(unavailable(error)),
    }
}

/// `GET`, and `PUT`/`PATCH`, which PostHog answers with the set unchanged.
async fn retrieve(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let set = match find(&state, &project, &id).await {
        Ok(set) => set,
        Err(response) => return response,
    };
    match release_of(&state.db, &set).await {
        Ok(release) => Json(set_json(&set, release.as_ref(), project.number)).into_response(),
        Err(error) => unavailable(error),
    }
}

async fn remove(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let set = match find(&state, &project, &id).await {
        Ok(set) => set,
        Err(response) => return response,
    };
    match delete_sets(&state, vec![set]).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => unavailable(error),
    }
}

async fn bulk_delete(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Map<String, Value>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let ids = match body.get("ids") {
        None | Some(Value::Null) => return invalid("invalid_input", "ids is required"),
        Some(Value::Array(ids)) => ids,
        Some(_) => return invalid("invalid_input", "ids must be a list"),
    };
    let Some(ids) = ids
        .iter()
        .map(|id| id.as_str().and_then(|id| uuid::Uuid::parse_str(id).ok()))
        .collect::<Option<HashSet<uuid::Uuid>>>()
    else {
        return invalid("invalid_input", "ids must be valid UUIDs");
    };
    let mut db = state.db.clone();
    let mut sets = Vec::new();
    for id in ids {
        match ErrorSymbolSet::filter_by_id(id).first().exec(&mut db).await {
            Ok(Some(set)) if set.project_id == project.id => sets.push(set),
            Ok(_) => {}
            Err(error) => return unavailable(error),
        }
    }
    let deleted = sets.len();
    match delete_sets(&state, sets).await {
        Ok(()) => Json(json!({ "deleted": deleted })).into_response(),
        Err(error) => unavailable(error),
    }
}

/// Deletes sets as PostHog does: frames keep their contents without the set, then the row, then the file.
pub(crate) async fn delete_sets(state: &AppState, sets: Vec<ErrorSymbolSet>) -> toasty::Result<()> {
    let mut db = state.db.clone();
    for set in sets {
        toasty::sql::statement(
            "UPDATE error_stack_frames SET symbol_set_id = NULL WHERE symbol_set_id = ?1",
        )
        .bind(set.id.as_bytes().to_vec())
        .exec(&mut db)
        .await?;
        let (project, id, reference) = (set.project_id, set.id, set.reference.clone());
        set.delete().exec(&mut db).await?;
        for path in [
            state.symbols.stored(project, id),
            state.symbols.pending(project, id),
            state.symbols.index_path(project, id),
        ] {
            if let Err(error) = tokio::fs::remove_file(&path).await
                && error.kind() != std::io::ErrorKind::NotFound
            {
                tracing::warn!(%error, path = %path.display(), "a deleted symbol set's file stayed");
            }
        }
        state.symbols.forget(project, id, &reference);
    }
    Ok(())
}

async fn download(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    headers: HeaderMap,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let set = match find(&state, &project, &id).await {
        Ok(set) if set.size.is_some() => set,
        Ok(_) => return not_found(),
        Err(response) => return response,
    };
    match state.symbols.download_token(project.id, set.id) {
        Ok(token) => Json(json!({ "url": file_url(&state, &headers, &project, set.id, &token) }))
            .into_response(),
        Err(error) => unavailable(error),
    }
}

#[derive(Deserialize)]
struct TokenQuery {
    token: Option<String>,
}

fn forbidden() -> Response {
    error(
        StatusCode::FORBIDDEN,
        "authentication_error",
        "permission_denied",
        "This link isn't valid or has expired.",
        None,
    )
}

/// The download URL `download` hands out: the stored bytes, without signing in.
async fn serve_file(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Ok(id) = uuid::Uuid::parse_str(&id) else {
        return not_found();
    };
    let target = query
        .token
        .as_deref()
        .and_then(|token| state.symbols.download_target(token));
    if target != Some((project.id, id)) {
        return forbidden();
    }
    match tokio::fs::read(state.symbols.stored(project.id, id)).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    HeaderValue::from_static("application/octet-stream"),
                ),
                (header::CACHE_CONTROL, HeaderValue::from_static("no-store")),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => not_found(),
    }
}

/// The upload URL `bulk_start_upload` hands out: `PUT` with the bytes as the body, or a multipart
/// `POST` with a `file` part, as CLIs before 0.18.9 send it. Its token stands for the sign-in.
async fn upload(
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Query(query): Query<TokenQuery>,
    method: Method,
    request: Request,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let set = match find(&state, &project, &id).await {
        Ok(set) => set,
        Err(response) => return response,
    };
    let valid = match (&query.token, &set.upload_token_hash, set.upload_expires_ms) {
        (Some(token), Some(expected), Some(expires)) => {
            expires > now_ms() && same(sha256_hex(token).as_bytes(), expected.as_bytes())
        }
        _ => false,
    };
    if !valid {
        return forbidden();
    }
    let declared = request
        .headers()
        .get(header::CONTENT_LENGTH)
        .and_then(|value| value.to_str().ok())
        .and_then(|value| value.parse::<u64>().ok());
    let overhead = if method == Method::POST {
        MULTIPART_OVERHEAD as u64
    } else {
        0
    };
    if declared.is_some_and(|length| length > MAX_SET_BYTES + overhead) {
        return too_large();
    }
    let part = match state.symbols.part(project.id, set.id).await {
        Ok(part) => part,
        Err(error) => return unavailable(error),
    };
    let written = if method == Method::POST {
        let mut form = match Multipart::from_request(request, &state).await {
            Ok(form) => form,
            Err(rejection) => return rejection.into_response(),
        };
        let mut written = Err(Refused::Invalid("The form has no file part."));
        loop {
            match form.next_field().await {
                Ok(Some(field)) if field.name() == Some("file") => {
                    written = write_part(&part, FieldChunks(field)).await;
                    break;
                }
                Ok(Some(_)) => {}
                Ok(None) => break,
                Err(_) => {
                    written = Err(Refused::Invalid("The form can't be read."));
                    break;
                }
            }
        }
        written
    } else {
        write_part(&part, BodyChunks(request.into_body())).await
    };
    let length = match written {
        Ok(length) => length,
        Err(refused) => {
            let _ = tokio::fs::remove_file(&part).await;
            return refused.into_response();
        }
    };
    if set
        .upload_length
        .is_some_and(|expected| u64::try_from(expected).ok() != Some(length))
    {
        let _ = tokio::fs::remove_file(&part).await;
        return invalid(
            "content_length_mismatch",
            "The upload's length differs from the content_length given when it started.",
        );
    }
    match tokio::fs::rename(&part, state.symbols.pending(project.id, set.id)).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => {
            let _ = tokio::fs::remove_file(&part).await;
            unavailable(error)
        }
    }
}

/// Compares in time that doesn't depend on where the bytes differ.
fn same(a: &[u8], b: &[u8]) -> bool {
    a.len() == b.len() && a.iter().zip(b).fold(0u8, |diff, (x, y)| diff | (x ^ y)) == 0
}

fn too_large() -> Response {
    error(
        StatusCode::PAYLOAD_TOO_LARGE,
        "validation_error",
        "file_too_large",
        "A symbol set can be at most 100 MiB.",
        None,
    )
}

enum Refused {
    TooLarge,
    Invalid(&'static str),
    Failed(std::io::Error),
}

impl IntoResponse for Refused {
    fn into_response(self) -> Response {
        match self {
            Self::TooLarge => too_large(),
            Self::Invalid(detail) => invalid("invalid_input", detail),
            Self::Failed(error) => unavailable(error),
        }
    }
}

/// Pieces of an upload as they arrive.
trait Chunks {
    async fn next(&mut self) -> Option<Result<axum::body::Bytes, ()>>;
}

struct BodyChunks(Body);

impl Chunks for BodyChunks {
    async fn next(&mut self) -> Option<Result<axum::body::Bytes, ()>> {
        loop {
            let frame =
                std::future::poll_fn(|cx| std::pin::Pin::new(&mut self.0).poll_frame(cx)).await?;
            match frame {
                Ok(frame) => {
                    if let Ok(data) = frame.into_data() {
                        return Some(Ok(data));
                    }
                }
                Err(_) => return Some(Err(())),
            }
        }
    }
}

struct FieldChunks<'a>(axum::extract::multipart::Field<'a>);

impl Chunks for FieldChunks<'_> {
    async fn next(&mut self) -> Option<Result<axum::body::Bytes, ()>> {
        self.0.chunk().await.map_err(|_| ()).transpose()
    }
}

/// Streams an upload into `path`, at most [`MAX_SET_BYTES`]; returns its length.
async fn write_part(path: &std::path::Path, mut chunks: impl Chunks) -> Result<u64, Refused> {
    let mut file = tokio::fs::File::create(path)
        .await
        .map_err(Refused::Failed)?;
    let mut length: u64 = 0;
    while let Some(chunk) = chunks.next().await {
        let chunk = chunk.map_err(|()| Refused::Invalid("The upload was cut short."))?;
        length += chunk.len() as u64;
        if length > MAX_SET_BYTES {
            return Err(Refused::TooLarge);
        }
        file.write_all(&chunk).await.map_err(Refused::Failed)?;
    }
    file.flush().await.map_err(Refused::Failed)?;
    file.sync_all().await.map_err(Refused::Failed)?;
    Ok(length)
}

/// One set named by a check or a start.
struct Entry {
    chunk_id: String,
    release_id: Option<uuid::Uuid>,
    content_hash: Option<String>,
    content_length: Option<u64>,
}

struct Batch {
    entries: Vec<Entry>,
    force: bool,
    skip_on_conflict: bool,
}

/// Reads a check or start body by PostHog's rules, or the 400 to answer.
async fn batch(
    state: &AppState,
    project: &Project,
    body: &Map<String, Value>,
) -> Result<Batch, Response> {
    let flag = |key: &str| body.get(key).and_then(Value::as_bool).unwrap_or(false);
    let (force, skip_on_conflict) = (flag("force"), flag("skip_on_conflict"));
    if force && skip_on_conflict {
        return Err(invalid(
            "invalid_conflict_handling",
            "force and skip_on_conflict can't both be set.",
        ));
    }
    let release = |value: Option<&Value>| -> Result<Option<uuid::Uuid>, Problem> {
        match value {
            None | Some(Value::Null) => Ok(None),
            Some(Value::String(id)) => uuid::Uuid::parse_str(id).map(Some).map_err(|_| {
                Problem::new(
                    "invalid_release_id",
                    format!("{id} is not a valid release id."),
                )
            }),
            Some(_) => Err(Problem::new(
                "invalid_release_id",
                "release_id must be a UUID.",
            )),
        }
    };
    let mut entries = Vec::new();
    if let Some(sets) = body.get("symbol_sets") {
        let Some(sets) = sets.as_array() else {
            return Err(invalid("invalid_input", "symbol_sets must be a list."));
        };
        for set in sets {
            let chunk_id = set
                .get("chunk_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let content_length = match set.get("content_length") {
                None | Some(Value::Null) => None,
                Some(length) => Some(length.as_u64().ok_or_else(|| {
                    invalid("invalid_input", "content_length must be a whole number.")
                })?),
            };
            entries.push(Entry {
                chunk_id: chunk_id.to_owned(),
                release_id: release(set.get("release_id")).map_err(Problem::into_response)?,
                content_hash: set
                    .get("content_hash")
                    .and_then(Value::as_str)
                    .filter(|hash| !hash.is_empty())
                    .map(str::to_owned),
                content_length,
            });
        }
    } else if let Some(Value::Array(ids)) = body.get("chunk_ids") {
        let release_id = release(body.get("release_id")).map_err(Problem::into_response)?;
        for id in ids {
            entries.push(Entry {
                chunk_id: id.as_str().unwrap_or_default().to_owned(),
                release_id,
                content_hash: None,
                content_length: None,
            });
        }
    } else {
        return Err(invalid("invalid_input", "symbol_sets is required."));
    }
    if entries.len() > MAX_ENTRIES {
        return Err(invalid(
            "invalid_input",
            &format!("At most {MAX_ENTRIES} symbol sets can be sent at once."),
        ));
    }
    let mut seen = HashSet::new();
    for entry in &entries {
        if entry.chunk_id.is_empty() || entry.chunk_id.len() > MAX_REF_BYTES {
            return Err(invalid(
                "invalid_chunk_ids",
                &format!("Every chunk_id must be 1 to {MAX_REF_BYTES} bytes."),
            ));
        }
        if !seen.insert(entry.chunk_id.as_str()) {
            return Err(invalid(
                "invalid_chunk_ids",
                &format!("Duplicate chunk_id: {}", entry.chunk_id),
            ));
        }
        if entry
            .content_hash
            .as_ref()
            .is_some_and(|hash| hash.len() > 256)
        {
            return Err(invalid("invalid_input", "content_hash is too long."));
        }
        if entry
            .content_length
            .is_some_and(|length| length > MAX_SET_BYTES)
        {
            return Err(invalid(
                "file_too_large",
                "A symbol set can be at most 100 MiB.",
            ));
        }
    }
    let mut db = state.db.clone();
    let releases: HashSet<uuid::Uuid> = entries
        .iter()
        .filter_map(|entry| entry.release_id)
        .collect();
    for id in releases {
        match ErrorRelease::filter_by_id(id).first().exec(&mut db).await {
            Ok(Some(release)) if release.project_id == project.id => {}
            Ok(_) => {
                return Err(invalid(
                    "invalid_release_id",
                    &format!("{id} is not a release of this project."),
                ));
            }
            Err(error) => return Err(unavailable(error)),
        }
    }
    Ok(Batch {
        entries,
        force,
        skip_on_conflict,
    })
}

/// The project's existing sets of a batch, by chunk id.
async fn existing(
    state: &AppState,
    project: &Project,
    entries: &[Entry],
) -> toasty::Result<HashMap<String, ErrorSymbolSet>> {
    let mut found = HashMap::new();
    let mut db = state.db.clone();
    for entry in entries {
        if let Some(set) =
            ErrorSymbolSet::filter_by_project_id_and_reference(project.id, &entry.chunk_id)
                .first()
                .exec(&mut db)
                .await?
        {
            found.insert(entry.chunk_id.clone(), set);
        }
    }
    Ok(found)
}

/// A 400 to answer, kept small until it is one.
struct Problem {
    code: &'static str,
    detail: String,
}

impl Problem {
    fn new(code: &'static str, detail: impl Into<String>) -> Self {
        Self {
            code,
            detail: detail.into(),
        }
    }
}

impl IntoResponse for Problem {
    fn into_response(self) -> Response {
        invalid(self.code, &self.detail)
    }
}

/// PostHog's rules: whether an entry needs an upload, or why the batch is refused.
fn needs_upload(
    set: Option<&ErrorSymbolSet>,
    entry: &Entry,
    batch: &Batch,
) -> Result<bool, Problem> {
    let Some(set) = set else {
        return Ok(true);
    };
    if let (Some(bound), Some(wanted)) = (set.release_id, entry.release_id)
        && bound != wanted
    {
        return Err(Problem::new(
            "release_id_mismatch",
            format!(
                "Symbol set {} already belongs to another release.",
                entry.chunk_id
            ),
        ));
    }
    match (&entry.content_hash, &set.content_hash) {
        (_, None) => Ok(true),
        (None, Some(_)) => Err(Problem::new(
            "content_hash_required",
            format!(
                "A content_hash is required to replace symbol set {}.",
                entry.chunk_id
            ),
        )),
        (Some(sent), Some(stored)) if sent == stored => Ok(false),
        (Some(_), Some(_)) if batch.force => Ok(true),
        (Some(_), Some(_)) if batch.skip_on_conflict => Ok(false),
        (Some(_), Some(_)) => Err(Problem::new(
            "content_hash_mismatch",
            format!(
                "Symbol set {} was uploaded with other content; use --skip-on-conflict or --force.",
                entry.chunk_id
            ),
        )),
    }
}

async fn check(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Map<String, Value>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let batch = match batch(&state, &project, &body).await {
        Ok(batch) => batch,
        Err(response) => return response,
    };
    let existing = match existing(&state, &project, &batch.entries).await {
        Ok(existing) => existing,
        Err(error) => return unavailable(error),
    };
    let mut needed = Vec::new();
    let mut unchanged = Vec::new();
    for entry in &batch.entries {
        let set = existing.get(&entry.chunk_id);
        match needs_upload(set, entry, &batch) {
            Ok(true) => needed.push(entry.chunk_id.clone()),
            Ok(false) => unchanged.extend(set),
            Err(problem) => return problem.into_response(),
        }
    }
    if let Err(error) = touch(&state, unchanged).await {
        return unavailable(error);
    }
    Json(json!({ "chunk_ids_to_upload": needed })).into_response()
}

/// Notes the sets' use, at most every 12 hours each, as PostHog does on every upload.
async fn touch<'a>(
    state: &AppState,
    sets: impl IntoIterator<Item = &'a ErrorSymbolSet>,
) -> toasty::Result<()> {
    let now = now_ms();
    let mut db = state.db.clone();
    for set in sets {
        if set
            .last_used_ms
            .is_none_or(|used| now - used >= 12 * 60 * 60 * 1000)
        {
            toasty::sql::statement("UPDATE error_symbol_sets SET last_used_ms = ?1 WHERE id = ?2")
                .bind(now)
                .bind(set.id.as_bytes().to_vec())
                .exec(&mut db)
                .await?;
        }
    }
    Ok(())
}

async fn start(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    headers: HeaderMap,
    Json(body): Json<Map<String, Value>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let batch = match batch(&state, &project, &body).await {
        Ok(batch) => batch,
        Err(response) => return response,
    };
    let existing = match existing(&state, &project, &batch.entries).await {
        Ok(existing) => existing,
        Err(error) => return unavailable(error),
    };
    let mut needed = Vec::new();
    let mut unchanged = Vec::new();
    for entry in &batch.entries {
        let set = existing.get(&entry.chunk_id);
        match needs_upload(set, entry, &batch) {
            Ok(true) => needed.push(entry),
            Ok(false) => unchanged.push(entry),
            Err(problem) => return problem.into_response(),
        }
    }
    let incoming: u64 = needed
        .iter()
        .map(|entry| entry.content_length.unwrap_or(MAX_SET_BYTES))
        .sum();
    match stored_bytes(&state).await {
        Ok(stored) if stored.saturating_add(incoming) > state.symbols.max_total_bytes() => {
            return invalid(
                "storage_full",
                &format!(
                    "Symbol sets would take more than the {} GiB this Oxtrail keeps for them; delete old \
                     ones in the project's settings, or raise OXTRAIL_SYMBOL_SETS_MAX_GB.",
                    state.symbols.max_total_bytes() / (1024 * 1024 * 1024)
                ),
            );
        }
        Ok(_) => {}
        Err(error) => return unavailable(error),
    }

    let now = now_ms();
    let mut id_map = Map::new();
    let mut db = state.db.clone();
    let mut tx = match db.transaction().await {
        Ok(tx) => tx,
        Err(error) => return unavailable(error),
    };
    for entry in unchanged {
        if let Some(set) = existing.get(&entry.chunk_id)
            && set.release_id.is_none()
            && let Some(release) = entry.release_id
            && let Err(error) = bind_release(&mut tx, set.id, release, now).await
        {
            return unavailable(error);
        }
    }
    for entry in needed {
        let token = match crate::projects::new_key("") {
            Ok(token) => token,
            Err(error) => return unavailable(error),
        };
        let length = entry
            .content_length
            .and_then(|length| i64::try_from(length).ok());
        let id = match existing.get(&entry.chunk_id) {
            Some(set) => {
                let mut set = set.clone();
                let release_id = set.release_id.or(entry.release_id);
                let updated = toasty::update!(set {
                    content_hash: None,
                    release_id: release_id,
                    upload_length: length,
                    upload_token_hash: Some(sha256_hex(&token)),
                    upload_expires_ms: Some(now + UPLOAD_FOR_MS),
                    last_used_ms: Some(now),
                })
                .exec(&mut tx)
                .await;
                if let Err(error) = updated {
                    return unavailable(error);
                }
                set.id
            }
            None => {
                let created = toasty::create!(ErrorSymbolSet {
                    id: uuid::Uuid::now_v7(),
                    project_id: project.id,
                    reference: entry.chunk_id.clone(),
                    release_id: entry.release_id,
                    upload_length: length,
                    upload_token_hash: Some(sha256_hex(&token)),
                    upload_expires_ms: Some(now + UPLOAD_FOR_MS),
                    created_at_ms: now,
                    last_used_ms: Some(now),
                })
                .exec(&mut tx)
                .await;
                match created {
                    Ok(set) => set.id,
                    Err(error) => return unavailable(error),
                }
            }
        };
        let url = file_url(&state, &headers, &project, id, &token);
        id_map.insert(
            entry.chunk_id.clone(),
            json!({
                "symbol_set_id": id,
                "presigned_url": { "url": url, "fields": {} },
                "presigned_put_url": url,
            }),
        );
    }
    if let Err(error) = tx.commit().await {
        return unavailable(error);
    }
    let unchanged: Vec<&ErrorSymbolSet> = existing
        .values()
        .filter(|set| !id_map.contains_key(&set.reference))
        .collect();
    if let Err(error) = touch(&state, unchanged).await {
        return unavailable(error);
    }
    for entry in &batch.entries {
        if let Some(set) = existing.get(&entry.chunk_id) {
            state.symbols.forget(project.id, set.id, &set.reference);
        }
    }
    (StatusCode::CREATED, Json(json!({ "id_map": id_map }))).into_response()
}

async fn bind_release(
    tx: &mut dyn toasty::Executor,
    set: uuid::Uuid,
    release: uuid::Uuid,
    now: i64,
) -> toasty::Result<()> {
    toasty::sql::statement(
        "UPDATE error_symbol_sets SET release_id = ?1, last_used_ms = ?2 WHERE id = ?3",
    )
    .bind(release.as_bytes().to_vec())
    .bind(now)
    .bind(set.as_bytes().to_vec())
    .exec(tx)
    .await
    .map(|_| ())
}

/// Bytes the sets and their indexes take on disk and their pending uploads may add.
async fn stored_bytes(state: &AppState) -> toasty::Result<u64> {
    stored_bytes_in(&state.db).await
}

/// [`stored_bytes`] of the database `db`.
pub(crate) async fn stored_bytes_in(db: &toasty::Db) -> toasty::Result<u64> {
    let rows = toasty::sql::query(
        "SELECT CAST(coalesce(sum(size), 0) + coalesce(sum(upload_length), 0) + coalesce(sum(index_size), 0) \
         AS INTEGER) FROM error_symbol_sets",
    )
    .column_types([Type::I64])
    .exec(&mut db.clone())
    .await?;
    Ok(match rows.first() {
        Some(toasty::stmt::Value::Record(record)) => match record.fields.first() {
            Some(toasty::stmt::Value::I64(bytes)) => u64::try_from(*bytes).unwrap_or(0),
            _ => 0,
        },
        _ => 0,
    })
}

async fn finish(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Map<String, Value>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let Some(hashes) = body.get("content_hashes").and_then(Value::as_object) else {
        return invalid("invalid_input", "content_hashes is required.");
    };
    if hashes.len() > MAX_ENTRIES {
        return invalid(
            "invalid_input",
            &format!("At most {MAX_ENTRIES} symbol sets can be finished at once."),
        );
    }
    let mut sets = Vec::new();
    for (id, hash) in hashes {
        let set = match find(&state, &project, id).await {
            Ok(set) => set,
            Err(response) if response.status() == StatusCode::NOT_FOUND => {
                return invalid(
                    "symbol_set_not_found",
                    &format!("Symbol set {id} doesn't exist."),
                );
            }
            Err(response) => return response,
        };
        let Some(hash) = hash
            .as_str()
            .filter(|hash| !hash.is_empty() && hash.len() <= 256)
        else {
            return invalid("invalid_input", "Each content hash must be a string.");
        };
        sets.push((set, hash.to_owned()));
    }
    let mut ready = Vec::new();
    for (set, hash) in sets {
        let pending = state.symbols.pending(project.id, set.id);
        let length = match tokio::fs::metadata(&pending).await {
            Ok(metadata) => metadata.len(),
            Err(_) => {
                return invalid(
                    "file_not_found",
                    &format!("Nothing was uploaded for symbol set {}.", set.id),
                );
            }
        };
        if length == 0 || length > MAX_SET_BYTES {
            let detail = format!("Symbol set {} is empty or larger than 100 MiB.", set.id);
            if let Err(error) = delete_sets(&state, vec![set]).await {
                return unavailable(error);
            }
            return invalid("file_too_large", &detail);
        }
        let kind = match header_of(&pending).await {
            Ok(kind) => kind,
            Err(reason) => {
                let _ = tokio::fs::remove_file(&pending).await;
                return invalid(
                    "invalid_file",
                    &format!("Symbol set {} isn't PostHog symbol data: {reason}", set.id),
                );
            }
        };
        ready.push((set, hash, length, kind));
    }
    let mut db = state.db.clone();
    for (set, hash, length, kind) in ready {
        let (project_id, id, reference) = (set.project_id, set.id, set.reference.clone());
        if let Err(error) = tokio::fs::rename(
            state.symbols.pending(project_id, id),
            state.symbols.stored(project_id, id),
        )
        .await
        {
            return unavailable(error);
        }
        let _ = tokio::fs::remove_file(state.symbols.index_path(project_id, id)).await;
        let uploaded_at_ms = now_ms();
        let mut set = set;
        let updated = toasty::update!(set {
            content_hash: Some(hash),
            size: i64::try_from(length).ok(),
            uploaded_at_ms: Some(uploaded_at_ms),
            index_size: None,
            upload_length: None,
            upload_token_hash: None,
            upload_expires_ms: None,
            failure_reason: None,
        })
        .exec(&mut db)
        .await;
        if let Err(error) = updated {
            return unavailable(error);
        }
        state.symbols.forget(project_id, id, &reference);
        if kind == container::APPLE_DSYM {
            state
                .symbols
                .queue_index(project_id, id, uploaded_at_ms, &reference);
        }
    }
    (StatusCode::CREATED, Json(json!({ "success": true }))).into_response()
}

/// Checks a file starts as PostHog's symbol data does; returns its type.
async fn header_of(path: &std::path::Path) -> Result<u32, String> {
    let mut file = tokio::fs::File::open(path)
        .await
        .map_err(|error| error.to_string())?;
    let mut head = vec![0u8; container::HEADER_BYTES];
    let mut read = 0;
    while read < head.len() {
        match file.read(&mut head[read..]).await {
            Ok(0) => break,
            Ok(count) => read += count,
            Err(error) => return Err(error.to_string()),
        }
    }
    head.truncate(read);
    container::check_header(&head)?;
    container::kind_of(path).ok_or_else(|| "Its header can't be read".to_owned())
}
