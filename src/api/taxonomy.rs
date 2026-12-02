//! `POST /api/projects/:id/mcp_tools/read_taxonomy/`, what PostHog's MCP tool `read-data-schema`
//! calls (`services/mcp/src/tools/posthogAiTools/`): Oxtrail's own text, from the stored definitions
//! and recent values (docs/compat/definitions.md §5).

use axum::Json;
use axum::extract::{Path, State};
use axum::response::{IntoResponse, Response};
use serde::Deserialize;
use serde_json::{Value, json};
use toasty::stmt::Type;

use super::definitions::sort_events;
use super::{find_project, unavailable};
use crate::auth::CurrentUser;
use crate::definitions::{EVENT_PROPERTY, GROUP_PROPERTY, PERSON_PROPERTY, event_id};
use crate::http::AppState;
use crate::models::{EventDefinition, EventProperty, Project, PropertyDefinition};
use crate::query::filters::Sql;

/// Events listed per page, at most.
const MAX_EVENTS: usize = 500;
/// Sample values come from this many of the newest events or persons…
pub(crate) const SAMPLE: i64 = 20_000;
/// …and this many of the most common are shown, each cut to this many characters.
const VALUES: i64 = 25;
const VALUE_CHARS: usize = 200;

#[derive(Deserialize)]
pub(super) struct Body {
    #[serde(default)]
    args: Value,
}

/// A read the tool can't answer: PostHog's `validation` failure, which the agent sees.
struct Refusal(String);

/// A failure reading the database, answered 503.
struct Unavailable(toasty::Error);

enum Failure {
    Refused(Refusal),
    Database(Unavailable),
}

impl From<toasty::Error> for Failure {
    fn from(error: toasty::Error) -> Self {
        Self::Database(Unavailable(error))
    }
}

fn refuse(text: impl Into<String>) -> Failure {
    Failure::Refused(Refusal(text.into()))
}

pub(super) async fn read(
    _: CurrentUser,
    State(state): State<AppState>,
    Path(project): Path<String>,
    Json(body): Json<Body>,
) -> Response {
    let project = match find_project(&state, &project).await {
        Ok(project) => project,
        Err(response) => return response,
    };
    let query = body.args.get("query").cloned().unwrap_or(Value::Null);
    match answer(&state, &project, &query).await {
        Ok(content) => Json(json!({ "success": true, "content": content })).into_response(),
        Err(Failure::Refused(Refusal(content))) => Json(json!({
            "success": false,
            "content": content,
            "error_type": "validation",
            "error_code": null,
        }))
        .into_response(),
        Err(Failure::Database(Unavailable(error))) => unavailable(error),
    }
}

async fn answer(state: &AppState, project: &Project, query: &Value) -> Result<String, Failure> {
    let text = |key: &str| query.get(key).and_then(Value::as_str);
    let required = |key: &str| {
        text(key)
            .filter(|value| !value.is_empty())
            .ok_or_else(|| refuse(format!("This read needs `{key}`.")))
    };
    match text("kind") {
        Some("events") => {
            let number = |key: &str| query.get(key).and_then(Value::as_u64);
            let limit =
                number("limit").map_or(MAX_EVENTS, |limit| (limit as usize).clamp(1, MAX_EVENTS));
            let offset = number("offset").unwrap_or(0) as usize;
            events(state, project, limit, offset).await
        }
        Some("event_properties") => event_properties(state, project, required("event_name")?).await,
        Some("entity_properties") => match entity(state, project, required("entity")?).await? {
            Entity::Person => person_properties(state, project).await,
            Entity::Session => Ok(NO_SESSION_PROPERTIES.to_owned()),
            Entity::Group(index, name) => group_properties(state, project, index, &name).await,
        },
        Some("event_property_values") => {
            let (event, property) = (required("event_name")?, required("property_name")?);
            event_values(state, project, event, property).await
        }
        Some("entity_property_values") => {
            let property = required("property_name")?;
            match entity(state, project, required("entity")?).await? {
                Entity::Person => person_values(state, project, property).await,
                Entity::Session => Ok(NO_SESSION_PROPERTIES.to_owned()),
                Entity::Group(index, name) => {
                    group_values(state, project, index, &name, property).await
                }
            }
        }
        Some("action_properties" | "action_property_values") => Err(refuse(
            "Oxtrail has no actions yet: read the events and their properties instead.",
        )),
        Some(other) => Err(refuse(format!(
            "There is no read of kind \"{other}\": use events, event_properties, entity_properties, \
             event_property_values or entity_property_values."
        ))),
        None => Err(refuse(
            "Say which read with `kind`, such as {\"kind\": \"events\"}.",
        )),
    }
}

enum Entity {
    Person,
    Session,
    /// A group type of the project: its index and name.
    Group(i64, String),
}

const NO_SESSION_PROPERTIES: &str =
    "Oxtrail has no session properties yet: use event and person properties.";

/// `person`, `session` or one of the project's group types, by name.
async fn entity(state: &AppState, project: &Project, name: &str) -> Result<Entity, Failure> {
    match name {
        "person" | "persons" => return Ok(Entity::Person),
        "session" | "sessions" => return Ok(Entity::Session),
        _ => {}
    }
    let types = crate::groups::read(&mut state.db.clone(), project.id).await?;
    if let Some((index, group_type)) = types.iter().find(|(_, group_type)| group_type == name) {
        return Ok(Entity::Group(*index, group_type.clone()));
    }
    let groups = if types.is_empty() {
        "this project has no group types yet".to_owned()
    } else {
        let names: Vec<String> = types
            .iter()
            .map(|(_, name)| format!("\"{name}\""))
            .collect();
        format!("this project's group types are {}", names.join(", "))
    };
    Err(refuse(format!(
        "There is no entity \"{name}\": use person, session or a group type ({groups})."
    )))
}

/// `name`, then ` — description` when someone wrote one.
fn line(name: &str, detail: Option<&str>, description: Option<&str>) -> String {
    let mut line = format!("- {name}");
    if let Some(detail) = detail {
        line += &format!(": {detail}");
    }
    if let Some(description) = description.filter(|text| !text.trim().is_empty()) {
        line += &format!(" — {}", description.trim());
    }
    line
}

async fn events(
    state: &AppState,
    project: &Project,
    limit: usize,
    offset: usize,
) -> Result<String, Failure> {
    let mut db = state.db.clone();
    let mut definitions: Vec<EventDefinition> = EventDefinition::filter_by_project_id(project.id)
        .exec(&mut db)
        .await?
        .into_iter()
        .filter(|definition| !definition.hidden)
        .collect();
    if definitions.is_empty() {
        return Ok("This project has no events yet.".to_owned());
    }
    sort_events(&mut definitions, None, false);
    let total = definitions.len();
    let shown: Vec<String> = definitions
        .iter()
        .skip(offset)
        .take(limit)
        .map(|definition| {
            let detail = definition
                .last_seen_at_ms
                .is_none()
                .then_some("defined, not seen yet");
            line(&definition.name, detail, definition.description.as_deref())
        })
        .collect();
    let mut text = format!(
        "Events of this project, the most recently seen first ({} to {} of {total}). Names \
         starting with $ are the ones PostHog's SDKs send on their own.\n{}",
        (offset + 1).min(total),
        (offset + shown.len()).min(total),
        shown.join("\n")
    );
    if offset + shown.len() < total {
        text += &format!("\nMore: read again with offset {}.", offset + shown.len());
    }
    Ok(text)
}

async fn event_properties(
    state: &AppState,
    project: &Project,
    event: &str,
) -> Result<String, Failure> {
    let mut db = state.db.clone();
    if EventDefinition::filter_by_id(event_id(project.id, event))
        .first()
        .exec(&mut db)
        .await?
        .is_none()
    {
        return Ok(format!(
            "This project has no event named \"{event}\": read {{\"kind\": \"events\"}} for the names it has."
        ));
    }
    let names: std::collections::HashSet<String> =
        EventProperty::filter_by_project_id_and_event(project.id, event)
            .exec(&mut db)
            .await?
            .into_iter()
            .map(|pair| pair.property)
            .collect();
    let mut definitions: Vec<PropertyDefinition> =
        PropertyDefinition::filter_by_project_id_and_kind(project.id, EVENT_PROPERTY)
            .exec(&mut db)
            .await?
            .into_iter()
            .filter(|definition| !definition.hidden && names.contains(&definition.name))
            .collect();
    if definitions.is_empty() {
        return Ok(format!("\"{event}\" events have had no properties."));
    }
    definitions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(format!(
        "Properties of \"{event}\" events, with their types ({}):\n{}",
        definitions.len(),
        lines(&definitions)
    ))
}

async fn person_properties(state: &AppState, project: &Project) -> Result<String, Failure> {
    let mut db = state.db.clone();
    let mut definitions: Vec<PropertyDefinition> =
        PropertyDefinition::filter_by_project_id_and_kind(project.id, PERSON_PROPERTY)
            .exec(&mut db)
            .await?
            .into_iter()
            .filter(|definition| !definition.hidden)
            .collect();
    if definitions.is_empty() {
        return Ok("Persons of this project have no properties yet.".to_owned());
    }
    definitions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(format!(
        "Person properties of this project, with their types ({}):\n{}",
        definitions.len(),
        lines(&definitions)
    ))
}

async fn group_properties(
    state: &AppState,
    project: &Project,
    index: i64,
    name: &str,
) -> Result<String, Failure> {
    let mut db = state.db.clone();
    let mut definitions: Vec<PropertyDefinition> =
        PropertyDefinition::filter_by_project_id_and_kind(project.id, GROUP_PROPERTY)
            .exec(&mut db)
            .await?
            .into_iter()
            .filter(|definition| definition.group_type_index == Some(index) && !definition.hidden)
            .collect();
    if definitions.is_empty() {
        return Ok(format!(
            "Groups of the type \"{name}\" have no properties yet."
        ));
    }
    definitions.sort_by(|a, b| a.name.cmp(&b.name));
    Ok(format!(
        "Properties of \"{name}\" groups, with their types ({}):\n{}",
        definitions.len(),
        lines(&definitions)
    ))
}

fn lines(definitions: &[PropertyDefinition]) -> String {
    definitions
        .iter()
        .map(|definition| {
            line(
                &definition.name,
                Some(
                    definition
                        .property_type
                        .as_deref()
                        .unwrap_or("type unknown"),
                ),
                definition.description.as_deref(),
            )
        })
        .collect::<Vec<_>>()
        .join("\n")
}

async fn event_values(
    state: &AppState,
    project: &Project,
    event: &str,
    property: &str,
) -> Result<String, Failure> {
    let mut sql = Sql::new(project.id);
    let value = sql
        .property("event", property)
        .map_err(|error| refuse(error.0))?
        .text();
    let event_bind = sql.binds.text(event);
    let statement = format!(
        "SELECT CAST(substr({value}, 1, {VALUE_CHARS}) AS TEXT), CAST(count(*) AS INTEGER) \
         FROM (SELECT event, properties FROM events WHERE project_id = ?1 \
         ORDER BY timestamp_ms DESC LIMIT {SAMPLE}) e \
         WHERE e.event = {event_bind} AND {value} IS NOT NULL \
         GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT {VALUES}"
    );
    let values = sample(state, sql, &statement).await?;
    Ok(if values.is_empty() {
        format!(
            "None of the newest {SAMPLE} events of this project is a \"{event}\" with \"{property}\" set."
        )
    } else {
        format!(
            "Values of \"{property}\" on \"{event}\" events, the most common first, from the newest {SAMPLE} \
             events of this project (with how many had each):\n{values}"
        )
    })
}

async fn person_values(
    state: &AppState,
    project: &Project,
    property: &str,
) -> Result<String, Failure> {
    let mut sql = Sql::new(project.id);
    let value = sql
        .property("person", property)
        .map_err(|error| refuse(error.0))?
        .text();
    let statement = format!(
        "SELECT CAST(substr({value}, 1, {VALUE_CHARS}) AS TEXT), CAST(count(*) AS INTEGER) \
         FROM (SELECT properties FROM people WHERE project_id = ?1 \
         ORDER BY created_at_ms DESC LIMIT {SAMPLE}) p \
         WHERE {value} IS NOT NULL GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT {VALUES}"
    );
    let values = sample(state, sql, &statement).await?;
    Ok(if values.is_empty() {
        format!("None of the newest {SAMPLE} persons of this project has \"{property}\" set.")
    } else {
        format!(
            "Values of the person property \"{property}\", the most common first, from the newest \
             {SAMPLE} persons of this project (with how many had each):\n{values}"
        )
    })
}

async fn group_values(
    state: &AppState,
    project: &Project,
    index: i64,
    name: &str,
    property: &str,
) -> Result<String, Failure> {
    let mut sql = Sql::new(project.id);
    let value = if property == "$group_key" {
        format!("NULLIF(g{index}.group_key, '')")
    } else {
        sql.group_property(index, property)
            .map_err(|error| refuse(error.0))?
            .text()
    };
    let statement = format!(
        "SELECT CAST(substr({value}, 1, {VALUE_CHARS}) AS TEXT), CAST(count(*) AS INTEGER) \
         FROM (SELECT group_key, properties FROM \"groups\" WHERE project_id = ?1 \
         AND group_type_index = {index} ORDER BY created_at_ms DESC LIMIT {SAMPLE}) g{index} \
         WHERE {value} IS NOT NULL GROUP BY 1 ORDER BY 2 DESC, 1 LIMIT {VALUES}"
    );
    let values = sample(state, sql, &statement).await?;
    Ok(if values.is_empty() {
        format!(
            "None of the newest {SAMPLE} \"{name}\" groups of this project has \"{property}\" set."
        )
    } else {
        format!(
            "Values of the \"{name}\" group property \"{property}\", the most common first, from the \
             newest {SAMPLE} \"{name}\" groups of this project (with how many had each):\n{values}"
        )
    })
}

/// The statement's `(value, count)` rows as lines, empty when there are none.
async fn sample(state: &AppState, sql: Sql, statement: &str) -> Result<String, Failure> {
    let rows = sql
        .binds
        .query(&state.db, statement, &[Type::String, Type::I64])
        .await?;
    Ok(rows
        .iter()
        .map(|row| format!("- {} ({})", row.text(0), row.int(1)))
        .collect::<Vec<_>>()
        .join("\n"))
}
