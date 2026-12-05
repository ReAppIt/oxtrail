//! Ported from PostHog's products/annotations/backend/tests/api/test_annotation.py (MIT), see THIRD_PARTY_NOTICES.md.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use std::collections::BTreeSet;
use tower::ServiceExt;

const AT: &str = "2024-01-01T00:00:00.000000Z";

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
    project: String,
    project_id: uuid::Uuid,
}

impl Setup {
    async fn new() -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let app = router(AppState::new(db.clone(), events));
        let request = Request::post("/api/signup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "Ann", "email": "ann@example.com", "password": "correct horse battery" })
                    .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        let mut setup = Self {
            app,
            db,
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            project_id: uuid::Uuid::nil(),
        };
        let project = setup.create_project("Shop").await;
        setup.switch(&project);
        setup
    }

    async fn create_project(&self, name: &str) -> Value {
        let (status, project) = self
            .call(Method::POST, "/api/projects/", json!({ "name": name }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        project
    }

    fn switch(&mut self, project: &Value) {
        self.project = project["id"].to_string();
        self.project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
    }

    async fn raw(
        &self,
        method: Method,
        path: &str,
        body: Value,
        auth: Option<&str>,
    ) -> (StatusCode, Vec<u8>) {
        let request = Request::builder().method(method).uri(path);
        let request = match auth {
            Some(key) => request.header(header::AUTHORIZATION, format!("Bearer {key}")),
            None => request.header(header::COOKIE, &self.cookie),
        };
        let request = request
            .header(header::CONTENT_TYPE, "application/json")
            .body(if body.is_null() {
                Body::empty()
            } else {
                Body::from(body.to_string())
            })
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (status, bytes.to_vec())
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, bytes) = self.raw(method, path, body, None).await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// `rest` under this project's annotations path.
    fn path(&self, rest: &str) -> String {
        format!("/api/projects/{}/annotations/{rest}", self.project)
    }

    async fn get(&self, rest: &str) -> (StatusCode, Value) {
        self.call(Method::GET, &self.path(rest), Value::Null).await
    }

    async fn post(&self, body: Value) -> (StatusCode, Value) {
        self.call(Method::POST, &self.path(""), body).await
    }

    async fn patch(&self, id: i64, body: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, &self.path(&format!("{id}/")), body)
            .await
    }

    async fn create(&self, body: Value) -> Value {
        let (status, annotation) = self.post(body).await;
        assert_eq!(status, StatusCode::CREATED, "{annotation}");
        annotation
    }

    /// The contents the list answers for `query`, in its order.
    async fn contents(&self, query: &str) -> Vec<String> {
        let (status, page) = self.get(query).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        results(&page)
            .iter()
            .map(|annotation| {
                annotation["content"]
                    .as_str()
                    .unwrap_or_default()
                    .to_owned()
            })
            .collect()
    }

    async fn ids(&self, query: &str) -> Vec<i64> {
        let (status, page) = self.get(query).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        results(&page)
            .iter()
            .map(|annotation| annotation["id"].as_i64().unwrap())
            .collect()
    }

    async fn insight(&self, name: &str) -> Value {
        let query = json!({ "kind": "TrendsQuery", "series": [{ "kind": "EventsNode", "event": "$pageview" }] });
        let (status, insight) = self
            .call(
                Method::POST,
                &format!("/api/projects/{}/insights/", self.project),
                json!({ "name": name, "derived_name": "Pageview count", "query": query }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{insight}");
        insight
    }

    async fn dashboard(&self, name: &str) -> i64 {
        let (status, dashboard) = self
            .call(
                Method::POST,
                &format!("/api/projects/{}/dashboards/", self.project),
                json!({ "name": name }),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{dashboard}");
        dashboard["id"].as_i64().unwrap()
    }

    /// Soft-deletes or restores an insight or dashboard (`table`) directly, as PostHog's tests save the model.
    async fn set_deleted(&self, table: &str, id: i64, deleted: bool) {
        toasty::sql::statement(format!("UPDATE {table} SET deleted = ?1 WHERE id = ?2"))
            .bind(deleted)
            .bind(id)
            .exec(&mut self.db.clone())
            .await
            .unwrap();
    }

    /// Stores `count` live project annotations directly, as many rows at a time as fit a statement.
    async fn insert(&self, count: usize) {
        for start in (0..count).step_by(200) {
            let rows = (start..count.min(start + 200))
                .map(|index| {
                    format!("(?1, ?2, 'filler {index}', {index}, 'project', 'USR', 0, 0, 0)")
                })
                .collect::<Vec<_>>()
                .join(", ");
            toasty::sql::statement(format!(
                "INSERT INTO annotations (project_id, organization_id, content, date_marker_ms, scope, \
                 creation_type, deleted, created_at_ms, updated_at_ms) VALUES {rows}"
            ))
            .bind(self.project_id.as_bytes().to_vec())
            .bind(oxtrail::organization::ID.as_bytes().to_vec())
            .exec(&mut self.db.clone())
            .await
            .unwrap();
        }
    }
}

fn results(page: &Value) -> &Vec<Value> {
    page["results"].as_array().unwrap()
}

fn refusal(answer: &Value) -> (&str, &str, &Value) {
    (
        answer["code"].as_str().unwrap_or_default(),
        answer["detail"].as_str().unwrap_or_default(),
        &answer["attr"],
    )
}

fn id(annotation: &Value) -> i64 {
    annotation["id"].as_i64().unwrap()
}

#[tokio::test]
async fn the_list_and_one_annotation_render_every_field() {
    let setup = Setup::new().await;
    let insight = setup.insight("Signups").await;
    let dashboard = setup.dashboard("Launch").await;
    let created = setup
        .create(json!({
            "content": "Shipped v2",
            "date_marker": "2024-01-02T03:04:05Z",
            "creation_type": "GIT",
            "scope": "project",
            "dashboard_item": insight["id"],
            "dashboard_id": dashboard,
            "emoji": "🚀",
            "hidden_in_user_interface": false,
        }))
        .await;
    let (_, page) = setup.get("").await;
    let (status, retrieved) = setup.get(&format!("{}/", id(&created))).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(results(&page)[0], retrieved);
    assert_eq!(created, retrieved);
    let (_, me) = setup
        .call(Method::GET, "/api/users/@me/", Value::Null)
        .await;
    let mut fields = retrieved.as_object().unwrap().clone();
    let created_at = fields.remove("created_at").unwrap();
    let updated_at = fields.remove("updated_at").unwrap();
    assert!(
        created_at.as_str().unwrap().ends_with('Z') && updated_at == created_at,
        "{created_at}"
    );
    assert_eq!(
        Value::Object(fields),
        json!({
            "id": id(&created),
            "content": "Shipped v2",
            "date_marker": "2024-01-02T03:04:05Z",
            "creation_type": "GIT",
            "dashboard_item": insight["id"],
            "dashboard_id": dashboard,
            "dashboard_name": "Launch",
            "insight_short_id": insight["short_id"],
            "insight_name": "Signups",
            "insight_derived_name": "Pageview count",
            "created_by": {
                "id": me["uuid"],
                "uuid": me["uuid"],
                "distinct_id": me["uuid"],
                "first_name": "Ann",
                "last_name": "",
                "email": "ann@example.com",
                "is_email_verified": null,
                "hedgehog_config": null,
                "role_at_organization": null,
            },
            "deleted": false,
            "scope": "project",
            "emoji": "🚀",
            "hidden_in_user_interface": false,
        })
    );
}

#[tokio::test]
async fn an_annotation_without_a_creator_or_insight_is_listed() {
    let setup = Setup::new().await;
    setup.insert(1).await;
    assert_eq!(setup.contents("").await, ["filler 0"]);
    let created = setup.create(json!({ "content": "hello world!" })).await;
    assert_eq!(created["scope"], "dashboard_item");
    assert_eq!(
        (&created["dashboard_item"], &created["date_marker"]),
        (&Value::Null, &Value::Null)
    );
}

#[tokio::test]
async fn a_page_walk_is_stable_when_annotations_share_a_date() {
    let setup = Setup::new().await;
    let mut created = Vec::new();
    for (content, at) in [
        ("earlier 0", "2024-01-01T00:00:00Z"),
        ("earlier 1", "2024-01-01T00:00:00Z"),
        ("later 0", "2024-01-02T00:00:00Z"),
        ("later 1", "2024-01-02T00:00:00Z"),
    ] {
        created.push(id(&setup
            .create(json!({ "content": content, "scope": "project", "date_marker": at }))
            .await));
    }
    let mut walked = setup.ids("?limit=2&offset=0").await;
    walked.extend(setup.ids("?limit=2&offset=2").await);
    assert_eq!(walked, [created[3], created[2], created[1], created[0]]);

    // PostgreSQL sorts NULL first in a descending order: undated annotations lead, newest first.
    let undated = id(&setup
        .create(json!({ "content": "undated", "scope": "project" }))
        .await);
    let undated_later = id(&setup
        .create(json!({ "content": "undated later", "scope": "project" }))
        .await);
    assert_eq!(
        setup.ids("?limit=3").await,
        [undated_later, undated, created[3]]
    );

    let (_, page) = setup.get("?limit=2&offset=2&scope=project").await;
    let base = setup.path("");
    assert_eq!(page["count"], 6);
    assert_eq!(
        page["next"],
        format!("{base}?limit=2&offset=4&scope=project")
    );
    assert_eq!(page["previous"], format!("{base}?limit=2&scope=project"));
    let (_, last) = setup.get("?limit=2&offset=4").await;
    assert_eq!(
        (&last["next"], last["previous"].as_str()),
        (&Value::Null, Some(&*format!("{base}?limit=2&offset=2")))
    );
}

#[tokio::test]
async fn organization_annotations_show_in_every_project_of_the_organization() {
    let mut setup = Setup::new().await;
    let first = setup.project.clone();
    let second = setup.create_project("Second team").await;
    setup.switch(&second);
    setup
        .create(json!({ "content": "Cross-project annotation!", "scope": "organization" }))
        .await;
    setup
        .create(json!({ "content": "Second only", "scope": "project" }))
        .await;
    let shared = setup
        .create(json!({ "content": "Shared later", "scope": "organization", "date_marker": AT }))
        .await;
    setup.project = first;
    setup.create(json!({ "content": "First only", "scope": "project", "date_marker": "2023-01-01T00:00:00Z" })).await;
    assert_eq!(
        setup.contents("").await,
        ["Cross-project annotation!", "Shared later", "First only"]
    );
    assert_eq!(
        setup.contents("?scope=organization").await,
        ["Cross-project annotation!", "Shared later"]
    );
    assert_eq!(setup.contents("?scope=project").await, ["First only"]);
    let (status, read) = setup.get(&format!("{}/", id(&shared))).await;
    assert_eq!(
        (status, read["content"].as_str()),
        (StatusCode::OK, Some("Shared later"))
    );
}

#[tokio::test]
async fn one_project_cannot_read_or_change_anothers_annotations() {
    let mut setup = Setup::new().await;
    let first = setup.project.clone();
    let second = setup.create_project("Second").await;
    setup.switch(&second);
    let theirs = setup
        .create(json!({ "content": "Theirs", "scope": "project" }))
        .await;
    let insight_scoped = setup.create(json!({ "content": "Theirs too" })).await;
    setup.project = first;
    assert!(setup.contents("").await.is_empty());
    for annotation in [&theirs, &insight_scoped] {
        let rest = format!("{}/", id(annotation));
        let (status, answer) = setup.get(&rest).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
        assert_eq!(
            answer,
            json!({ "type": "invalid_request", "code": "not_found", "detail": "No Annotation matches the given query.", "attr": null })
        );
        for method in [Method::PATCH, Method::PUT] {
            let (status, _) = setup
                .call(method, &setup.path(&rest), json!({ "content": "Mine now" }))
                .await;
            assert_eq!(status, StatusCode::NOT_FOUND);
        }
        let (status, _) = setup
            .patch(id(annotation), json!({ "deleted": true }))
            .await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
    setup.switch(&second);
    assert_eq!(setup.contents("").await, ["Theirs too", "Theirs"]);
}

#[tokio::test]
async fn creating_sets_the_project_the_user_and_the_creation_type() {
    let setup = Setup::new().await;
    let created = setup
        .create(json!({
            "content": "Marketing campaign",
            "scope": "organization",
            "date_marker": "2020-01-01T00:00:00.000000Z",
            "team": 999,
        }))
        .await;
    assert_eq!(created["content"], "Marketing campaign");
    assert_eq!(created["scope"], "organization");
    assert_eq!(created["date_marker"], "2020-01-01T00:00:00Z");
    assert_eq!(created["creation_type"], "USR");
    assert_eq!(created["created_by"]["email"], "ann@example.com");
    assert_eq!(setup.ids("").await, [id(&created)]);

    let bot = setup
        .create(json!({ "content": "Deploy", "scope": "organization", "date_marker": AT, "creation_type": "GIT" }))
        .await;
    let (_, read) = setup.get(&format!("{}/", id(&bot))).await;
    assert_eq!(read["creation_type"], "GIT");
}

#[tokio::test]
async fn narrowing_an_organization_annotation_moves_it_to_the_project_that_asked() {
    let mut setup = Setup::new().await;
    let first = setup.project.clone();
    let annotation = setup
        .create(json!({ "content": "hello world!", "scope": "organization" }))
        .await;
    let second = setup.create_project("Second team").await;
    setup.switch(&second);
    let (status, changed) = setup
        .patch(id(&annotation), json!({ "scope": "project" }))
        .await;
    assert_eq!(
        (status, changed["scope"].as_str()),
        (StatusCode::OK, Some("project"))
    );
    assert_eq!(setup.ids("").await, [id(&annotation)]);
    setup.project = first;
    assert!(setup.ids("").await.is_empty());
}

#[tokio::test]
async fn updating_changes_only_the_fields_sent() {
    let setup = Setup::new().await;
    let annotation = setup
        .create(json!({ "content": "hello world!", "emoji": "🎉" }))
        .await;
    let (status, changed) = setup
        .patch(
            id(&annotation),
            json!({ "content": "Updated text", "scope": "organization" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        (
            &changed["content"],
            &changed["scope"],
            &changed["date_marker"],
            &changed["emoji"]
        ),
        (
            &json!("Updated text"),
            &json!("organization"),
            &Value::Null,
            &json!("🎉")
        )
    );
    let (status, cleared) = setup.patch(id(&annotation), json!({ "emoji": null })).await;
    assert_eq!((status, &cleared["emoji"]), (StatusCode::OK, &Value::Null));

    let (status, put) = setup
        .call(
            Method::PUT,
            &setup.path(&format!("{}/", id(&annotation))),
            json!({ "content": "Put" }),
        )
        .await;
    assert_eq!(
        (status, put["content"].as_str(), put["scope"].as_str()),
        (StatusCode::OK, Some("Put"), Some("organization"))
    );
}

#[tokio::test]
async fn emoji_are_kept_whole_and_blank_is_null() {
    let setup = Setup::new().await;
    for (emoji, expected) in [
        ("🚀", json!("🚀")),
        ("👨‍👩‍👦", json!("👨‍👩‍👦")),
        (&*"🚀".repeat(16), json!("🚀".repeat(16))),
        ("", Value::Null),
        ("   ", Value::Null),
    ] {
        let created = setup
            .create(json!({ "content": "Release shipped", "scope": "project", "date_marker": AT, "emoji": emoji }))
            .await;
        assert_eq!(created["emoji"], expected, "{emoji}");
    }
    let (status, answer) = setup
        .post(json!({ "content": "Release shipped", "scope": "project", "emoji": "🚀".repeat(17) }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refusal(&answer),
        (
            "max_length",
            "Ensure this field has no more than 16 characters; it has 17.",
            &json!("emoji")
        )
    );
}

#[tokio::test]
async fn content_holds_8192_characters_and_refuses_one_more() {
    let setup = Setup::new().await;
    let created = setup
        .create(json!({ "content": "é".repeat(8_192), "scope": "project" }))
        .await;
    assert_eq!(created["content"].as_str().unwrap().chars().count(), 8_192);
    let (status, answer) = setup
        .post(json!({ "content": "é".repeat(8_193), "scope": "project" }))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refusal(&answer),
        (
            "max_length",
            "Ensure this field has no more than 8192 characters; it has 8193.",
            &json!("content")
        )
    );
    let (status, answer) = setup
        .patch(id(&created), json!({ "content": "x".repeat(8_193) }))
        .await;
    assert_eq!(
        (status, refusal(&answer).2),
        (StatusCode::BAD_REQUEST, &json!("content"))
    );
}

#[tokio::test]
async fn hidden_in_user_interface_defaults_to_null_and_filters_the_list() {
    let setup = Setup::new().await;
    let created = setup
        .create(json!({ "content": "Release shipped", "scope": "project", "date_marker": AT }))
        .await;
    assert_eq!(created["hidden_in_user_interface"], Value::Null);
    let (status, cleared) = setup
        .patch(id(&created), json!({ "content": "unset" }))
        .await;
    assert_eq!(status, StatusCode::OK, "{cleared}");
    let hidden = setup
        .create(
            json!({ "content": "hidden", "scope": "project", "hidden_in_user_interface": true }),
        )
        .await;
    assert_eq!(hidden["hidden_in_user_interface"], true);
    setup
        .create(
            json!({ "content": "visible", "scope": "project", "hidden_in_user_interface": false }),
        )
        .await;
    for (query, expected) in [
        ("", vec!["hidden", "visible", "unset"]),
        ("?hidden_in_user_interface=false", vec!["visible", "unset"]),
        ("?hidden_in_user_interface=0", vec!["visible", "unset"]),
        ("?hidden_in_user_interface=banana", vec!["visible", "unset"]),
        ("?hidden_in_user_interface=true", vec!["hidden"]),
        ("?hidden_in_user_interface=1", vec!["hidden"]),
        ("?hidden_in_user_interface=YES", vec!["hidden"]),
    ] {
        let got: BTreeSet<String> = setup.contents(query).await.into_iter().collect();
        let expected: BTreeSet<String> = expected.into_iter().map(str::to_owned).collect();
        assert_eq!(got, expected, "{query}");
    }
    let (status, cleared) = setup
        .patch(id(&hidden), json!({ "hidden_in_user_interface": null }))
        .await;
    assert_eq!(
        (status, &cleared["hidden_in_user_interface"]),
        (StatusCode::OK, &Value::Null)
    );
}

#[tokio::test]
async fn delete_is_refused_and_patch_deletes_and_restores() {
    let setup = Setup::new().await;
    let annotation = setup
        .create(json!({ "content": "Kept", "scope": "project" }))
        .await;
    let rest = format!("{}/", id(&annotation));
    let (status, body) = setup
        .raw(Method::DELETE, &setup.path(&rest), Value::Null, None)
        .await;
    assert_eq!((status, body.len()), (StatusCode::METHOD_NOT_ALLOWED, 0));
    assert_eq!(setup.ids("").await, [id(&annotation)]);

    let (status, deleted) = setup
        .patch(id(&annotation), json!({ "deleted": true }))
        .await;
    assert_eq!(
        (status, &deleted["deleted"]),
        (StatusCode::OK, &json!(true))
    );
    assert!(setup.ids("").await.is_empty());
    assert_eq!(setup.get(&rest).await.0, StatusCode::NOT_FOUND);
    let (status, _) = setup
        .call(Method::PUT, &setup.path(&rest), json!({ "deleted": false }))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, restored) = setup
        .patch(id(&annotation), json!({ "deleted": false }))
        .await;
    assert_eq!(
        (status, &restored["deleted"]),
        (StatusCode::OK, &json!(false))
    );
    assert_eq!(setup.ids("").await, [id(&annotation)]);
}

#[tokio::test]
async fn the_list_filters_by_scope_dates_and_search() {
    let setup = Setup::new().await;
    for (content, scope) in [
        ("organization scoped", "organization"),
        ("project scoped", "project"),
        ("insight scoped", "dashboard_item"),
        ("dashboard scoped", "dashboard"),
    ] {
        setup.insert_scoped(content, scope).await;
    }
    for (scope, expected) in [
        ("organization", "organization scoped"),
        ("project", "project scoped"),
        ("insight", "insight scoped"),
        ("dashboard_item", "insight scoped"),
        ("dashboard", "dashboard scoped"),
    ] {
        assert_eq!(
            setup.contents(&format!("?scope={scope}")).await,
            [expected],
            "{scope}"
        );
    }
    assert_eq!(setup.contents("").await.len(), 4);

    for scope in ["project", "organization"] {
        let inside = setup
            .create(json!({ "content": format!("{scope} inside"), "scope": scope, "date_marker": "2023-01-01T10:30:00Z" }))
            .await;
        setup
            .create(json!({ "content": format!("{scope} before"), "scope": scope, "date_marker": "2023-01-01T09:00:00Z" }))
            .await;
        let query = format!(
            "?date_from=2023-01-01T10:00:00%2B00:00&date_to=2023-01-01T11:00:00%2B00:00&scope={scope}"
        );
        assert_eq!(setup.ids(&query).await, [id(&inside)], "{scope}");
    }
    assert_eq!(
        setup.contents("?date_from=2023-01-01T10:00:00").await,
        ["organization inside", "project inside"]
    );
    assert_eq!(
        setup.contents("?date_to=2023-01-01").await,
        Vec::<String>::new()
    );

    assert_eq!(
        setup.contents("?search=INSIDE%20project").await,
        ["project inside"]
    );
    assert_eq!(
        setup.contents("?search=%22project%20before%22").await,
        ["project before"]
    );
    assert_eq!(setup.contents("?search=100%25").await, Vec::<String>::new());
    let (_, one) = setup.get("?search=organization,scoped").await;
    assert_eq!(one["count"], 1);
}

impl Setup {
    async fn insert_scoped(&self, content: &str, scope: &str) {
        toasty::sql::statement(
            "INSERT INTO annotations (project_id, organization_id, content, scope, creation_type, deleted, \
             created_at_ms, updated_at_ms) VALUES (?1, ?2, ?3, ?4, 'USR', 0, 0, 0)",
        )
        .bind(self.project_id.as_bytes().to_vec())
        .bind(oxtrail::organization::ID.as_bytes().to_vec())
        .bind(content.to_owned())
        .bind(scope.to_owned())
        .exec(&mut self.db.clone())
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn filters_narrow_one_annotation_too() {
    let setup = Setup::new().await;
    let annotation = setup
        .create(json!({ "content": "Project", "scope": "project", "date_marker": AT }))
        .await;
    let rest = format!("{}/", id(&annotation));
    assert_eq!(
        setup.get(&format!("{rest}?scope=project")).await.0,
        StatusCode::OK
    );
    assert_eq!(
        setup.get(&format!("{rest}?scope=dashboard")).await.0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        setup.get(&format!("{rest}?date_to=2023-01-01")).await.0,
        StatusCode::NOT_FOUND
    );
    let path = setup.path(&format!("{rest}?scope=organization"));
    assert_eq!(
        setup
            .call(Method::PATCH, &path, json!({ "content": "x" }))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        setup.get(&format!("{rest}?scope=nope")).await.0,
        StatusCode::BAD_REQUEST
    );
}

#[tokio::test]
async fn wrong_filters_answer_posthogs_400() {
    let setup = Setup::new().await;
    let none = &Value::Null;
    for (query, detail) in [
        ("?scope=invalid_scope", "Invalid scope: invalid_scope"),
        (
            "?date_from=invalid_date&date_to=2024-01-01T11:00:00Z",
            "Invalid date range: date_from must be a valid ISO 8601 date",
        ),
        (
            "?date_from=2024-01-01T11:00:00Z&date_to=invalid_date",
            "Invalid date range: date_to must be a valid ISO 8601 date",
        ),
        (
            "?date_from=2024-01-01T11:00:00Z&date_to=2024-01-01T10:00:00Z",
            "Invalid date range: date_from must be before date_to",
        ),
    ] {
        let (status, answer) = setup.get(query).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{query}");
        assert_eq!(refusal(&answer), ("invalid", detail, none), "{query}");
        assert_eq!(answer["type"], "validation_error");
    }
}

#[tokio::test]
async fn writes_are_refused_as_posthogs_serializer_refuses_them() {
    let setup = Setup::new().await;
    let none = &Value::Null;
    let (status, answer) = setup.post(json!({ "scope": "recording" })).await;
    assert_eq!(
        (status, refusal(&answer)),
        (
            StatusCode::BAD_REQUEST,
            ("invalid", "Recording scope is deprecated", none)
        )
    );
    for (body, expected) in [
        (
            json!([1]),
            (
                "invalid",
                "Invalid data. Expected a dictionary, but got list.",
                None,
            ),
        ),
        (
            json!({ "content": ["a"] }),
            ("invalid", "Not a valid string.", Some("content")),
        ),
        (
            json!({ "content": "a\u{0}b" }),
            (
                "null_characters_not_allowed",
                "Null characters are not allowed.",
                Some("content"),
            ),
        ),
        (
            json!({ "date_marker": "yesterday" }),
            (
                "invalid",
                "Datetime has wrong format. Use one of these formats instead: YYYY-MM-DDThh:mm[:ss[.uuuuuu]][+HH:MM|-HH:MM|Z].",
                Some("date_marker"),
            ),
        ),
        (
            json!({ "creation_type": "BOT" }),
            (
                "invalid_choice",
                "\"BOT\" is not a valid choice.",
                Some("creation_type"),
            ),
        ),
        (
            json!({ "creation_type": null }),
            ("null", "This field may not be null.", Some("creation_type")),
        ),
        (
            json!({ "dashboard_item": true }),
            (
                "incorrect_type",
                "Incorrect type. Expected pk value, received bool.",
                Some("dashboard_item"),
            ),
        ),
        (
            json!({ "dashboard_id": "seven" }),
            (
                "invalid",
                "A valid integer is required.",
                Some("dashboard_id"),
            ),
        ),
        (
            json!({ "deleted": null }),
            ("null", "This field may not be null.", Some("deleted")),
        ),
        (
            json!({ "deleted": "maybe" }),
            ("invalid", "Must be a valid boolean.", Some("deleted")),
        ),
        (
            json!({ "scope": "team" }),
            (
                "invalid_choice",
                "\"team\" is not a valid choice.",
                Some("scope"),
            ),
        ),
        (
            json!({ "hidden_in_user_interface": 2 }),
            (
                "invalid",
                "Must be a valid boolean.",
                Some("hidden_in_user_interface"),
            ),
        ),
        (
            json!({ "content": 7, "creation_type": "BOT", "scope": "team" }),
            (
                "invalid_choice",
                "\"BOT\" is not a valid choice.",
                Some("creation_type"),
            ),
        ),
    ] {
        let (status, answer) = setup.post(body.clone()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{body}");
        let attr = expected.2.map_or(Value::Null, |attr| json!(attr));
        assert_eq!(refusal(&answer), (expected.0, expected.1, &attr), "{body}");
    }
    assert!(setup.ids("").await.is_empty());
}

#[tokio::test]
async fn a_dashboard_must_be_the_projects_own() {
    let mut setup = Setup::new().await;
    let own = setup.dashboard("Test Dashboard").await;
    let created = setup
        .create(json!({ "content": "Dashboard annotation", "scope": "dashboard", "date_marker": AT, "dashboard_id": own }))
        .await;
    assert_eq!(
        (&created["dashboard_id"], created["dashboard_name"].as_str()),
        (&json!(own), Some("Test Dashboard"))
    );
    let first = setup.project.clone();
    let other = setup.create_project("Other Team").await;
    setup.switch(&other);
    let theirs = setup.dashboard("Other Dashboard").await;
    setup.project = first;
    let not_found = (
        StatusCode::BAD_REQUEST,
        ("invalid", "Dashboard not found.", &json!("dashboard_id")),
    );
    for dashboard in [json!(999_999), json!(theirs), json!(format!("{theirs}.0"))] {
        let (status, answer) = setup
            .post(json!({ "content": "Dashboard annotation", "scope": "dashboard", "dashboard_id": dashboard }))
            .await;
        assert_eq!((status, refusal(&answer)), not_found, "{dashboard}");
        let (status, answer) = setup
            .patch(id(&created), json!({ "dashboard_id": dashboard }))
            .await;
        assert_eq!((status, refusal(&answer)), not_found, "{dashboard}");
    }
}

#[tokio::test]
async fn an_insight_must_be_the_projects_own() {
    let mut setup = Setup::new().await;
    let own = setup.insight("My Insight").await;
    let created = setup
        .create(json!({ "content": "Insight annotation", "scope": "dashboard_item", "date_marker": AT, "dashboard_item": own["id"] }))
        .await;
    assert_eq!(created["dashboard_item"], own["id"]);
    let first = setup.project.clone();
    let other = setup.create_project("Other Team").await;
    setup.switch(&other);
    let theirs = setup.insight("Other Insight").await;
    setup.project = first;
    for insight in [json!(999_999), theirs["id"].clone()] {
        let detail = format!("Invalid pk \"{insight}\" - object does not exist.");
        let expected = (
            StatusCode::BAD_REQUEST,
            ("does_not_exist", detail.as_str(), &json!("dashboard_item")),
        );
        let (status, answer) = setup
            .post(json!({ "content": "Insight annotation", "scope": "dashboard_item", "dashboard_item": insight }))
            .await;
        assert_eq!((status, refusal(&answer)), expected);
        let (status, answer) = setup
            .patch(id(&created), json!({ "dashboard_item": insight }))
            .await;
        assert_eq!((status, refusal(&answer)), expected);
    }
}

#[tokio::test]
async fn insight_and_dashboard_scopes_need_their_parent() {
    let setup = Setup::new().await;
    let insight = setup.insight("Parent").await;
    let dashboard = setup.dashboard("Parent").await;
    let stored = |scope: &str, with: &str| {
        let mut body = json!({ "content": "Original annotation", "scope": scope });
        match with {
            "insight" => body["dashboard_item"] = insight["id"].clone(),
            "dashboard" => body["dashboard_id"] = json!(dashboard),
            _ => {}
        }
        body
    };
    let cases: [(&str, Option<Value>, Value, Option<&str>); 12] = [
        (
            "create_insight_scope",
            None,
            json!({ "scope": "dashboard_item" }),
            Some("dashboard_item"),
        ),
        (
            "create_dashboard_scope",
            None,
            json!({ "scope": "dashboard" }),
            Some("dashboard_id"),
        ),
        (
            "patch_to_insight_scope",
            Some(stored("project", "")),
            json!({ "scope": "dashboard_item" }),
            Some("dashboard_item"),
        ),
        (
            "patch_to_dashboard_scope",
            Some(stored("project", "")),
            json!({ "scope": "dashboard" }),
            Some("dashboard_id"),
        ),
        (
            "patch_clears_insight",
            Some(stored("dashboard_item", "insight")),
            json!({ "scope": "dashboard_item", "dashboard_item": null }),
            Some("dashboard_item"),
        ),
        (
            "patch_keeps_stored_insight",
            Some(stored("dashboard_item", "insight")),
            json!({ "scope": "dashboard_item" }),
            None,
        ),
        (
            "patch_keeps_stored_dashboard",
            Some(stored("dashboard", "dashboard")),
            json!({ "scope": "dashboard" }),
            None,
        ),
        (
            "patch_without_scope_on_default_row",
            Some(stored("dashboard_item", "")),
            json!({ "content": "edited" }),
            None,
        ),
        (
            "patch_clears_dashboard_without_scope",
            Some(stored("dashboard", "dashboard")),
            json!({ "dashboard_id": null }),
            Some("dashboard_id"),
        ),
        (
            "patch_clears_insight_without_scope",
            Some(stored("dashboard_item", "insight")),
            json!({ "dashboard_item": null }),
            Some("dashboard_item"),
        ),
        (
            "ui_edit_of_default_row",
            Some(stored("dashboard_item", "")),
            json!({ "content": "edited", "scope": "dashboard_item", "dashboard_item": null, "dashboard_id": null }),
            None,
        ),
        (
            "ui_edit_of_detached_dashboard_row",
            Some(stored("dashboard", "detached")),
            json!({ "content": "edited", "scope": "dashboard", "dashboard_item": null, "dashboard_id": null }),
            None,
        ),
    ];
    for (name, existing, payload, refused) in cases {
        let (status, answer) = match existing {
            None => {
                let mut body = json!({ "content": "Scoped annotation", "date_marker": AT });
                body.as_object_mut()
                    .unwrap()
                    .extend(payload.as_object().unwrap().clone());
                setup.post(body).await
            }
            Some(existing) => {
                let annotation = if name == "ui_edit_of_detached_dashboard_row"
                    || name.ends_with("default_row")
                {
                    let scope = existing["scope"].as_str().unwrap().to_owned();
                    setup.insert_scoped("Original annotation", &scope).await;
                    setup.ids(&format!("?scope={scope}")).await[0]
                } else {
                    id(&setup.create(existing).await)
                };
                setup.patch(annotation, payload).await
            }
        };
        match refused {
            None => assert!(status.is_success(), "{name}: {answer}"),
            Some(attr) => {
                assert_eq!(status, StatusCode::BAD_REQUEST, "{name}");
                assert_eq!(answer["attr"], attr, "{name}");
            }
        }
    }
}

#[tokio::test]
async fn annotations_of_a_deleted_insight_or_dashboard_are_hidden_until_it_is_restored() {
    let setup = Setup::new().await;
    let insight = setup.insight("My Insight").await;
    let dashboard = setup.dashboard("My Dashboard").await;
    let on_insight = setup
        .create(json!({ "content": "Insight annotation", "dashboard_item": insight["id"] }))
        .await;
    let on_dashboard = setup
        .create(json!({ "content": "Dashboard annotation", "scope": "dashboard", "dashboard_id": dashboard }))
        .await;
    for (table, parent, annotation) in [
        ("insights", insight["id"].as_i64().unwrap(), &on_insight),
        ("dashboards", dashboard, &on_dashboard),
    ] {
        assert!(setup.ids("").await.contains(&id(annotation)));
        setup.set_deleted(table, parent, true).await;
        assert!(!setup.ids("").await.contains(&id(annotation)), "{table}");
        let rest = format!("{}/", id(annotation));
        assert_eq!(setup.get(&rest).await.0, StatusCode::NOT_FOUND, "{table}");
        assert_eq!(
            setup
                .patch(id(annotation), json!({ "content": "edited" }))
                .await
                .0,
            StatusCode::NOT_FOUND
        );
        setup.set_deleted(table, parent, false).await;
        assert!(setup.ids("").await.contains(&id(annotation)), "{table}");
    }
}

#[tokio::test]
async fn project_and_organization_annotations_survive_a_deleted_parent() {
    let setup = Setup::new().await;
    for (scope, table) in [
        ("project", "dashboards"),
        ("project", "insights"),
        ("organization", "dashboards"),
    ] {
        let insight = setup.insight("My Insight").await;
        let dashboard = setup.dashboard("My Dashboard").await;
        let echoed = json!({ "dashboard_item": insight["id"], "dashboard_id": dashboard });
        let mut body = json!({ "content": "Rolled out the new checkout", "scope": scope });
        body.as_object_mut()
            .unwrap()
            .extend(echoed.as_object().unwrap().clone());
        let annotation = setup.create(body).await;
        let parent = if table == "dashboards" {
            dashboard
        } else {
            insight["id"].as_i64().unwrap()
        };
        setup.set_deleted(table, parent, true).await;
        assert!(setup.ids("").await.contains(&id(&annotation)));
        assert_eq!(
            setup.get(&format!("{}/", id(&annotation))).await.0,
            StatusCode::OK
        );
        let mut edit = json!({ "content": "Rolled back the new checkout" });
        edit.as_object_mut()
            .unwrap()
            .extend(echoed.as_object().unwrap().clone());
        let (status, edited) = setup.patch(id(&annotation), edit).await;
        assert_eq!(
            (status, edited["content"].as_str()),
            (StatusCode::OK, Some("Rolled back the new checkout")),
            "{edited}"
        );
        let mut delete = json!({ "deleted": true });
        delete
            .as_object_mut()
            .unwrap()
            .extend(echoed.as_object().unwrap().clone());
        assert_eq!(setup.patch(id(&annotation), delete).await.0, StatusCode::OK);
        assert!(!setup.ids("").await.contains(&id(&annotation)));
    }
}

#[tokio::test]
async fn a_deleted_parent_cannot_be_pointed_at() {
    let setup = Setup::new().await;
    let insight = setup.insight("Soft deleted insight").await;
    let insight = insight["id"].as_i64().unwrap();
    let dashboard = setup.dashboard("Soft deleted dashboard").await;
    setup.set_deleted("insights", insight, true).await;
    setup.set_deleted("dashboards", dashboard, true).await;
    for (scope, attr, parent) in [
        ("dashboard_item", "dashboard_item", insight),
        ("dashboard", "dashboard_id", dashboard),
        ("project", "dashboard_item", insight),
        ("project", "dashboard_id", dashboard),
    ] {
        let (status, bytes) = setup
            .raw(
                Method::POST,
                &setup.path(""),
                json!({ "content": "x", "scope": scope, attr: parent }),
                None,
            )
            .await;
        let answer: Value = serde_json::from_slice(&bytes).unwrap();
        assert_eq!(
            (status, &answer["attr"]),
            (StatusCode::BAD_REQUEST, &json!(attr)),
            "{scope} {attr}"
        );
        assert!(!String::from_utf8(bytes).unwrap().contains("Soft deleted"));
    }
    let annotation = setup
        .create(json!({ "content": "Rolled out", "scope": "project" }))
        .await;
    for (attr, parent) in [("dashboard_item", insight), ("dashboard_id", dashboard)] {
        let (status, answer) = setup.patch(id(&annotation), json!({ attr: parent })).await;
        assert_eq!(
            (status, &answer["attr"]),
            (StatusCode::BAD_REQUEST, &json!(attr))
        );
    }
    // A parent deleted after it was stored keeps the annotation, but can't become its scope.
    let insight = setup.insight("Deleted later").await["id"].as_i64().unwrap();
    let dashboard = setup.dashboard("Deleted later").await;
    let annotation = setup
        .create(json!({ "content": "Rolled out", "scope": "project", "dashboard_item": insight, "dashboard_id": dashboard }))
        .await;
    setup.set_deleted("insights", insight, true).await;
    setup.set_deleted("dashboards", dashboard, true).await;
    for (scope, attr, detail) in [
        (
            "dashboard_item",
            "dashboard_item",
            "This insight is deleted. Restore it, or pick a different scope.",
        ),
        (
            "dashboard",
            "dashboard_id",
            "This dashboard is deleted. Restore it, or pick a different scope.",
        ),
    ] {
        let (status, answer) = setup
            .patch(id(&annotation), json!({ "scope": scope }))
            .await;
        assert_eq!(
            (status, &answer["attr"], &answer["detail"]),
            (StatusCode::BAD_REQUEST, &json!(attr), &json!(detail)),
            "{answer}"
        );
    }
}

#[tokio::test]
async fn a_project_holds_10000_live_annotations_and_refuses_one_more() {
    let mut setup = Setup::new().await;
    setup.insert(9_999).await;
    let last = setup
        .create(json!({ "content": "ten thousandth", "scope": "project" }))
        .await;
    let refused = (
        StatusCode::BAD_REQUEST,
        (
            "max_annotations",
            "This project would have 10,001 annotations; a project can have at most 10,000. Delete one first.",
            &Value::Null,
        ),
    );
    let (status, answer) = setup
        .post(json!({ "content": "one more", "scope": "project" }))
        .await;
    assert_eq!((status, refusal(&answer)), refused);

    // A deleted annotation doesn't count, and restoring one is a write that adds one.
    let (status, _) = setup.patch(id(&last), json!({ "deleted": true })).await;
    assert_eq!(status, StatusCode::OK);
    let replacement = setup
        .create(json!({ "content": "replacement", "scope": "project" }))
        .await;
    let (status, answer) = setup.patch(id(&last), json!({ "deleted": false })).await;
    assert_eq!((status, refusal(&answer)), refused);
    let created_deleted = setup
        .post(json!({ "content": "born deleted", "deleted": true }))
        .await;
    assert_eq!(created_deleted.0, StatusCode::CREATED);

    // Taking over another project's organization annotation adds one to this project.
    let shared = setup.create_project("Shared").await;
    let full = setup.project.clone();
    setup.switch(&shared);
    let organization = setup
        .create(json!({ "content": "everyone", "scope": "organization" }))
        .await;
    setup.project = full;
    let (status, answer) = setup
        .patch(id(&organization), json!({ "scope": "project" }))
        .await;
    assert_eq!((status, refusal(&answer)), refused);
    let (status, _) = setup
        .patch(
            id(&replacement),
            json!({ "content": "edits pass at the bound" }),
        )
        .await;
    assert_eq!(status, StatusCode::OK);

    // A page is cut at 1,000 rows, as PostHog cuts `limit`.
    for (query, rows) in [
        ("?limit=1000", 1_000),
        ("?limit=1001", 1_000),
        ("", 1_000),
        ("?limit=0", 1_000),
        ("?limit=7", 7),
    ] {
        let (status, page) = setup.get(query).await;
        assert_eq!(
            (status, results(&page).len()),
            (StatusCode::OK, rows),
            "{query}"
        );
        assert_eq!(page["count"], 10_001, "{query}");
    }
}

#[tokio::test]
async fn search_holds_200_characters_and_16_words() {
    let setup = Setup::new().await;
    setup
        .create(json!({ "content": "a b c d e f g h i j k l m n o p", "scope": "project" }))
        .await;
    let words = |count: usize| {
        (0..count)
            .map(|index| char::from(b'a' + index as u8).to_string())
            .collect::<Vec<_>>()
            .join("%20")
    };
    assert_eq!(
        setup
            .contents(&format!("?search={}", words(16)))
            .await
            .len(),
        1
    );
    let (status, answer) = setup.get(&format!("?search={}", words(17))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refusal(&answer),
        (
            "max_length",
            "search has 17 words; it can have at most 16.",
            &json!("search")
        )
    );

    assert!(
        setup
            .contents(&format!("?search={}", "x".repeat(200)))
            .await
            .is_empty()
    );
    let (status, answer) = setup
        .get(&format!("?search={}", "%C3%A9".repeat(201)))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        refusal(&answer),
        (
            "max_length",
            "search is 201 characters; it can be at most 200.",
            &json!("search")
        )
    );
}

#[tokio::test]
async fn a_personal_api_key_and_the_environments_path_reach_the_same_annotations() {
    let setup = Setup::new().await;
    let (status, key) = setup
        .call(
            Method::POST,
            "/api/personal_api_keys/",
            json!({ "label": "MCP" }),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{key}");
    let key = key["value"].as_str().unwrap();
    let path = format!("/api/environments/{}/annotations", setup.project);
    let (status, bytes) = setup
        .raw(
            Method::POST,
            &path,
            json!({ "content": "From the MCP server", "scope": "project" }),
            Some(key),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let created: Value = serde_json::from_slice(&bytes).unwrap();
    let (status, bytes) = setup
        .raw(
            Method::GET,
            &format!("{path}/{}/", id(&created)),
            Value::Null,
            Some(key),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(serde_json::from_slice::<Value>(&bytes).unwrap(), created);
    assert_eq!(setup.contents("").await, ["From the MCP server"]);
    let (status, _) = setup
        .raw(Method::GET, &path, Value::Null, Some("phx_wrong"))
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);
}

#[tokio::test]
async fn the_change_feed_is_not_served() {
    let setup = Setup::new().await;
    let (status, answer) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{}/change_feed/", setup.project),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        answer["detail"],
        "Oxtrail doesn't serve the change feed yet."
    );
}
