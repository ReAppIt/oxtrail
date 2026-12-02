//! Releases, as PostHog's CLI and error tracking API keep them (docs/compat/errors.md §5), and the
//! release an exception belongs to, as cymbal finds it.

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use axum::{Json, Router};
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sha2::{Digest, Sha512};

use super::symbol_sets::{delete_sets, invalid, invalid_attr, not_found, page};
use super::{cut_chars, hex};
use crate::api::rows::iso;
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::{ErrorRelease, ErrorSymbolSet, Project};

/// PostHog's `hash_id` column length.
const MAX_HASH_CHARS: usize = 128;
/// Oxtrail's: names and versions longer than this are refused.
const MAX_TEXT_CHARS: usize = 1_000;
/// Oxtrail's: release metadata larger than this is refused.
const MAX_METADATA_BYTES: usize = 64 * 1024;
/// cymbal drops an exception's release metadata past this.
const MAX_EVENT_METADATA_BYTES: usize = 8 * 1024;

pub fn routes() -> Router<AppState> {
    Router::new()
        .route(
            "/api/projects/{project}/error_tracking/releases/",
            get(list).post(create),
        )
        .route(
            "/api/projects/{project}/error_tracking/releases/hash/{hash}/",
            get(by_hash),
        )
        .route(
            "/api/projects/{project}/error_tracking/releases/{id}/",
            get(retrieve).put(update).patch(update).delete(remove),
        )
}

/// SHA-512 hex of the name then the version, as PostHog's CLI makes a release's `hash_id`.
pub fn hash_id(name: &str, version: &str) -> String {
    let mut hasher = Sha512::new();
    hasher.update(name.as_bytes());
    hasher.update(version.as_bytes());
    hex(&hasher.finalize())
}

/// A release in PostHog's API shape; `team_id` is the project's number.
pub fn release_json(release: &ErrorRelease, team_id: i64) -> Value {
    json!({
        "id": release.id,
        "hash_id": release.hash_id,
        "team_id": team_id,
        "created_at": iso(release.created_at_ms),
        "metadata": metadata(release),
        "version": release.version,
        "project": release.name,
    })
}

fn metadata(release: &ErrorRelease) -> Value {
    release
        .metadata
        .as_deref()
        .and_then(|text| serde_json::from_str(text).ok())
        .unwrap_or(Value::Null)
}

/// How an `$exception` names its release: by id, or by its app's namespace, version and build.
#[derive(Debug, Default)]
pub struct Hints {
    pub id: Option<uuid::Uuid>,
    pub hash: Option<String>,
}

impl Hints {
    pub fn read(properties: &Map<String, Value>) -> Self {
        let text = |key: &str| {
            properties
                .get(key)
                .and_then(Value::as_str)
                .filter(|text| !text.is_empty())
        };
        let id = text("$release_id").and_then(|id| uuid::Uuid::parse_str(id).ok());
        let hash = match (text("$app_namespace"), text("$app_version")) {
            (Some(namespace), Some(version)) => Some(hash_id(
                namespace,
                &match text("$app_build") {
                    Some(build) => format!("{version}+{build}"),
                    None => version.to_owned(),
                },
            )),
            _ => None,
        };
        Self { id, hash }
    }

    pub fn is_empty(&self) -> bool {
        self.id.is_none() && self.hash.is_none()
    }
}

/// Sets cymbal's `$exception_release` and fills `$app_namespace`, `$app_version` and `$app_build`
/// where the event has none.
pub fn apply(properties: &mut Map<String, Value>, release: &ErrorRelease) {
    let mut value = json!({
        "id": release.id,
        "version": cut_chars(&release.version, 255),
        "project": cut_chars(&release.name, 255),
        "timestamp": iso(release.created_at_ms),
    });
    let mut metadata = metadata(release);
    if let Some(url) = metadata
        .pointer_mut("/git/remote_url")
        .and_then(|url| url.as_str().map(without_credentials))
    {
        metadata["git"]["remote_url"] = json!(url);
    }
    if !metadata.is_null() && metadata.to_string().len() <= MAX_EVENT_METADATA_BYTES {
        value["metadata"] = metadata;
    }
    properties.insert("$exception_release".into(), value);
    let (version, build) = match release.version.rsplit_once('+') {
        Some((version, build)) => (version, Some(build)),
        None => (release.version.as_str(), None),
    };
    for (key, filled) in [
        ("$app_namespace", Some(release.name.as_str())),
        ("$app_version", Some(version)),
        ("$app_build", build),
    ] {
        if let Some(filled) = filled
            && properties.get(key).is_none_or(Value::is_null)
        {
            properties.insert(key.into(), json!(filled));
        }
    }
}

/// `scheme://user:secret@host/…` without `user:secret@`.
fn without_credentials(url: &str) -> String {
    let Some(start) = url.find("://").map(|at| at + 3) else {
        return url.to_owned();
    };
    let authority_end = url[start..].find('/').map_or(url.len(), |at| start + at);
    match url[start..authority_end].rfind('@') {
        Some(at) => format!("{}{}", &url[..start], &url[start + at + 1..]),
        None => url.to_owned(),
    }
}

#[derive(Deserialize)]
struct ListQuery {
    project: Option<String>,
    version: Option<String>,
    limit: Option<usize>,
    offset: Option<usize>,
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
    let mut db = state.db.clone();
    let mut releases = match ErrorRelease::filter_by_project_id(project.id)
        .exec(&mut db)
        .await
    {
        Ok(releases) => releases,
        Err(error) => return unavailable(error),
    };
    releases.retain(|release| {
        query
            .project
            .as_ref()
            .is_none_or(|name| &release.name == name)
            && query
                .version
                .as_ref()
                .is_none_or(|version| &release.version == version)
    });
    releases.sort_by_key(|release| std::cmp::Reverse((release.created_at_ms, release.id)));
    let base = format!("/api/projects/{}/error_tracking/releases/", project.number);
    let mut filters = Vec::new();
    for (key, value) in [("project", &query.project), ("version", &query.version)] {
        if let Some(value) = value {
            filters.push((key, value.clone()));
        }
    }
    let limit = query.limit.unwrap_or(100).clamp(1, 1_000);
    let offset = query.offset.unwrap_or(0);
    let results: Vec<Value> = releases
        .iter()
        .skip(offset)
        .take(limit)
        .map(|release| release_json(release, project.number))
        .collect();
    Json(page(
        &base,
        &filters,
        releases.len(),
        limit,
        offset,
        results,
    ))
    .into_response()
}

async fn create(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Map<String, Value>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let text = |key: &str| {
        body.get(key)
            .and_then(Value::as_str)
            .map(str::trim)
            .filter(|text| !text.is_empty())
    };
    let Some(version) = text("version") else {
        return invalid_attr("required", "Version is required", "version");
    };
    let Some(name) = text("project") else {
        return invalid_attr("required", "Project is required", "project");
    };
    for (attr, value) in [("version", version), ("project", name)] {
        if value.chars().count() > MAX_TEXT_CHARS {
            return invalid_attr(
                "max_length",
                &format!("Ensure this field has no more than {MAX_TEXT_CHARS} characters."),
                attr,
            );
        }
    }
    let hash = text("hash_id").map_or_else(|| hash_id(name, version), str::to_owned);
    if hash.chars().count() > MAX_HASH_CHARS {
        return invalid_attr(
            "max_length",
            &format!("Ensure this field has no more than {MAX_HASH_CHARS} characters."),
            "hash_id",
        );
    }
    let metadata = match metadata_text(body.get("metadata")) {
        Ok(metadata) => metadata,
        Err(detail) => return invalid_attr("invalid_input", &detail, "metadata"),
    };
    let mut db = state.db.clone();
    let created = toasty::create!(ErrorRelease {
        id: uuid::Uuid::now_v7(),
        project_id: project.id,
        hash_id: hash.clone(),
        version: version.to_owned(),
        name: name.to_owned(),
        metadata,
        created_at_ms: now_ms(),
    })
    .exec(&mut db)
    .await;
    match created {
        Ok(release) => (
            StatusCode::CREATED,
            Json(release_json(&release, project.number)),
        )
            .into_response(),
        Err(error) => match ErrorRelease::filter_by_project_id_and_hash_id(project.id, &hash)
            .first()
            .exec(&mut db)
            .await
        {
            Ok(Some(_)) => invalid(
                "release_hash_in_use",
                &format!("A release with hash_id {hash} already exists."),
            ),
            _ => unavailable(error),
        },
    }
}

/// `metadata` as stored: a JSON object, or nothing; else what is wrong with it.
fn metadata_text(value: Option<&Value>) -> Result<Option<String>, String> {
    match value {
        None | Some(Value::Null) => Ok(None),
        Some(object @ Value::Object(_)) => {
            let text = object.to_string();
            if text.len() > MAX_METADATA_BYTES {
                return Err(format!(
                    "metadata must be at most {MAX_METADATA_BYTES} bytes."
                ));
            }
            Ok(Some(text))
        }
        Some(_) => Err("metadata must be an object.".to_owned()),
    }
}

/// The release `id` names in `project`, or the 404 to answer.
async fn find(state: &AppState, project: &Project, id: &str) -> Result<ErrorRelease, Response> {
    let id = uuid::Uuid::parse_str(id).map_err(|_| not_found())?;
    let mut db = state.db.clone();
    match ErrorRelease::filter_by_id(id).first().exec(&mut db).await {
        Ok(Some(release)) if release.project_id == project.id => Ok(release),
        Ok(_) => Err(not_found()),
        Err(error) => Err(unavailable(error)),
    }
}

async fn retrieve(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    match find(&state, &project, &id).await {
        Ok(release) => Json(release_json(&release, project.number)).into_response(),
        Err(response) => response,
    }
}

async fn by_hash(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, hash)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    match ErrorRelease::filter_by_project_id_and_hash_id(project.id, &hash)
        .first()
        .exec(&mut db)
        .await
    {
        Ok(Some(release)) => Json(release_json(&release, project.number)).into_response(),
        Ok(None) => not_found(),
        Err(error) => unavailable(error),
    }
}

/// PostHog's `PUT`/`PATCH`: any of version, project, hash_id and metadata; 204.
async fn update(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
    Json(body): Json<Map<String, Value>>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut release = match find(&state, &project, &id).await {
        Ok(release) => release,
        Err(response) => return response,
    };
    let text = |key: &str| body.get(key).and_then(Value::as_str).map(str::trim);
    let version = text("version").unwrap_or(&release.version).to_owned();
    let name = text("project").unwrap_or(&release.name).to_owned();
    let hash = text("hash_id").unwrap_or(&release.hash_id).to_owned();
    for (attr, value, limit) in [
        ("version", &version, MAX_TEXT_CHARS),
        ("project", &name, MAX_TEXT_CHARS),
        ("hash_id", &hash, MAX_HASH_CHARS),
    ] {
        if value.is_empty() {
            return invalid_attr("blank", "This field may not be blank.", attr);
        }
        if value.chars().count() > limit {
            return invalid_attr(
                "max_length",
                &format!("Ensure this field has no more than {limit} characters."),
                attr,
            );
        }
    }
    let metadata = if body.contains_key("metadata") {
        match metadata_text(body.get("metadata")) {
            Ok(metadata) => metadata,
            Err(detail) => return invalid_attr("invalid_input", &detail, "metadata"),
        }
    } else {
        release.metadata.clone()
    };
    let mut db = state.db.clone();
    if hash != release.hash_id {
        match ErrorRelease::filter_by_project_id_and_hash_id(project.id, &hash)
            .first()
            .exec(&mut db)
            .await
        {
            Ok(Some(_)) => {
                return invalid(
                    "release_hash_in_use",
                    &format!("A release with hash_id {hash} already exists."),
                );
            }
            Ok(None) => {}
            Err(error) => return unavailable(error),
        }
    }
    match toasty::update!(release {
        version: version,
        name: name,
        hash_id: hash,
        metadata: metadata,
    })
    .exec(&mut db)
    .await
    {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => unavailable(error),
    }
}

/// Deletes the release and, as PostHog's foreign key cascades, its symbol sets.
async fn remove(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, id)): Path<(String, String)>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let release = match find(&state, &project, &id).await {
        Ok(release) => release,
        Err(response) => return response,
    };
    let mut db = state.db.clone();
    let sets = match ErrorSymbolSet::filter_by_release_id(Some(release.id))
        .exec(&mut db)
        .await
    {
        Ok(sets) => sets,
        Err(error) => return unavailable(error),
    };
    if let Err(error) = delete_sets(&state, sets).await {
        return unavailable(error);
    }
    match release.delete().exec(&mut db).await {
        Ok(()) => StatusCode::NO_CONTENT.into_response(),
        Err(error) => unavailable(error),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hints_follow_the_clis_hash() {
        let properties =
            json!({ "$app_namespace": "shop", "$app_version": "1.2", "$app_build": "7" });
        let hints = Hints::read(properties.as_object().unwrap());
        assert_eq!(hints.hash.unwrap(), hash_id("shop", "1.2+7"));
        assert!(hints.id.is_none());
    }

    #[test]
    fn credentials_leave_the_remote_url() {
        assert_eq!(
            without_credentials("https://bot:ghp_x@github.com/a/b.git"),
            "https://github.com/a/b.git"
        );
        assert_eq!(
            without_credentials("git@github.com:a/b.git"),
            "git@github.com:a/b.git"
        );
    }
}
