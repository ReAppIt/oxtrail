//! Stack frame records: frames a symbol set resolved, with their source context, served as PostHog's
//! `stack_frames/batch_get` serves them (docs/compat/errors.md §6).

use std::collections::{BTreeSet, HashMap};

use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use axum::routing::post;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use serde_json::{Value, json};
use toasty::Executor;
use toasty::stmt::Type;
use toasty_core::schema::db::Type as Db;

use super::releases::release_json;
use super::symbol_sets::invalid;
use crate::api::rows::{Binds, iso};
use crate::api::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::http::AppState;
use crate::models::ErrorRelease;

/// Most frames one `batch_get` asks for, as PostHog takes.
const MAX_RAW_IDS: usize = 1_000;
/// Records one `INSERT` writes.
const ROWS: usize = 100;

/// A resolved frame for the writer to keep.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct FrameRecord {
    pub raw_id: String,
    pub symbol_set_id: Option<uuid::Uuid>,
    /// The resolved frame as JSON.
    pub contents: String,
    pub resolved: bool,
    /// `{before, line, after}` as JSON.
    pub context: Option<String>,
}

impl FrameRecord {
    pub fn weight(&self) -> usize {
        64 + self.raw_id.len() + self.contents.len() + self.context.as_ref().map_or(0, String::len)
    }
}

/// Inserts or replaces `records` of `project`, [`ROWS`] an `INSERT`, each raw id at most once.
pub async fn store(
    db: &mut dyn Executor,
    project: uuid::Uuid,
    records: &[&FrameRecord],
    now_ms: i64,
) -> toasty::Result<()> {
    use toasty_core::stmt::Value as Bound;
    for chunk in records.chunks(ROWS) {
        let rows: Vec<String> = (0..chunk.len())
            .map(|row| {
                let at = row * 7;
                format!(
                    "(?{}, ?{}, ?{}, ?{}, ?{}, ?{}, ?{})",
                    at + 1,
                    at + 2,
                    at + 3,
                    at + 4,
                    at + 5,
                    at + 6,
                    at + 7
                )
            })
            .collect();
        let mut statement = toasty::sql::statement(format!(
            "INSERT INTO error_stack_frames \
             (project_id, raw_id, symbol_set_id, contents, resolved, context, created_at_ms) \
             VALUES {} \
             ON CONFLICT (project_id, raw_id) DO UPDATE SET symbol_set_id = excluded.symbol_set_id, \
             contents = excluded.contents, resolved = excluded.resolved, context = excluded.context",
            rows.join(", ")
        ));
        for record in chunk {
            // Typed, since Toasty can't infer the type of a NULL.
            let set = record
                .symbol_set_id
                .map_or(Bound::Null, |id| id.as_bytes().to_vec().into());
            let context = record.context.clone().map_or(Bound::Null, Into::into);
            statement = statement
                .bind(project.as_bytes().to_vec())
                .bind(record.raw_id.clone())
                .bind_typed(set, Db::Blob)
                .bind(record.contents.clone())
                .bind(i64::from(record.resolved))
                .bind_typed(context, Db::Text)
                .bind(now_ms);
        }
        statement.exec(db).await?;
    }
    Ok(())
}

pub fn routes() -> Router<AppState> {
    Router::new().route(
        "/api/projects/{project}/error_tracking/stack_frames/batch_get/",
        post(batch_get),
    )
}

#[derive(Deserialize)]
struct BatchGet {
    raw_ids: Option<Vec<String>>,
    /// A symbol set's id or ref.
    symbol_set: Option<String>,
}

async fn batch_get(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<BatchGet>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let mut binds = Binds::new(project.id);
    let filter = match (&body.raw_ids, &body.symbol_set) {
        (Some(raw_ids), _) => {
            let distinct: BTreeSet<&String> = raw_ids.iter().collect();
            if distinct.len() > MAX_RAW_IDS {
                return invalid(
                    "invalid_input",
                    &format!("At most {MAX_RAW_IDS} raw_ids can be requested at once."),
                );
            }
            if distinct.is_empty() {
                return Json(json!({ "results": [] })).into_response();
            }
            let placeholders: Vec<String> =
                distinct.iter().map(|raw_id| binds.text(raw_id)).collect();
            format!("f.raw_id IN ({})", placeholders.join(", "))
        }
        (None, Some(set)) => {
            let by_id = uuid::Uuid::parse_str(set).ok();
            let reference = binds.text(set);
            match by_id {
                Some(id) => format!("(s.id = {} OR s.reference = {reference})", binds.uuid(id)),
                None => format!("s.reference = {reference}"),
            }
        }
        (None, None) => return invalid("invalid_input", "raw_ids or symbol_set is required"),
    };
    let sql = format!(
        "SELECT f.raw_id, CAST(f.contents AS TEXT), CAST(f.resolved AS INTEGER), CAST(f.context AS TEXT), \
         CAST(f.created_at_ms AS INTEGER), CAST(s.reference AS TEXT), s.release_id \
         FROM error_stack_frames f LEFT JOIN error_symbol_sets s ON s.id = f.symbol_set_id \
         WHERE f.project_id = ?1 AND {filter} ORDER BY f.raw_id LIMIT {MAX_RAW_IDS}"
    );
    let rows = match binds
        .query(
            &state.db,
            &sql,
            &[
                Type::String,
                Type::String,
                Type::I64,
                Type::String,
                Type::I64,
                Type::String,
                Type::Bytes,
            ],
        )
        .await
    {
        Ok(rows) => rows,
        Err(error) => return unavailable(error),
    };
    let mut releases: HashMap<uuid::Uuid, Value> = HashMap::new();
    let mut db = state.db.clone();
    for id in rows.iter().filter_map(|row| row.optional_uuid(6)) {
        if releases.contains_key(&id) {
            continue;
        }
        match ErrorRelease::filter_by_id(id).first().exec(&mut db).await {
            Ok(Some(release)) => {
                releases.insert(id, release_json(&release, project.number));
            }
            Ok(None) => {}
            Err(error) => return unavailable(error),
        }
    }
    let results: Vec<Value> = rows
        .iter()
        .map(|row| {
            let raw_id = row.text(0);
            let parse = |text: Option<String>| {
                text.and_then(|text| serde_json::from_str::<Value>(&text).ok())
                    .unwrap_or(Value::Null)
            };
            json!({
                "id": uuid::Uuid::new_v5(&project.id, raw_id.as_bytes()),
                "raw_id": raw_id,
                "created_at": iso(row.int(4)),
                "contents": parse(row.optional_text(1)),
                "resolved": row.int(2) != 0,
                "context": parse(row.optional_text(3)),
                "symbol_set_ref": row.optional_text(5),
                "release": row
                    .optional_uuid(6)
                    .and_then(|id| releases.get(&id).cloned()),
            })
        })
        .collect();
    Json(json!({ "results": results })).into_response()
}
