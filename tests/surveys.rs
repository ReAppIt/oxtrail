//! Surveys (docs/compat/surveys.md): the API, what the SDKs fetch, the rows intake keeps, the results, and the bounds.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use serde_json::{Value, json};
use toasty::stmt::{Type, Value as Sql};
use tower::ServiceExt;

/// 2026-01-01T00:00:00Z.
const T0: i64 = 1_767_225_600_000;
const START: &str = "2026-01-01T00:00:00Z";

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
}

struct Project {
    number: i64,
    id: uuid::Uuid,
    token: String,
}

impl Project {
    fn surveys(&self) -> String {
        format!("/api/projects/{}/surveys/", self.number)
    }

    fn survey(&self, id: &str) -> String {
        format!("/api/projects/{}/surveys/{id}/", self.number)
    }
}

impl Setup {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    /// A server whose state `adjust` changed first.
    async fn with(adjust: impl FnOnce(&mut AppState)) -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10_000);
        let mut state = AppState::new(db.clone(), events);
        adjust(&mut state);
        let app = router(state);
        let request = Request::post("/api/signup")
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "name": "Ann", "email": "ann@example.com", "password": "correct horse battery" })
                    .to_string(),
            ))
            .unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
        Self {
            app,
            db,
            cookie: cookie.split(';').next().unwrap().to_owned(),
        }
    }

    async fn project(&self, name: &str) -> Project {
        let (status, project) = self
            .call(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": name })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        Project {
            number: project["id"].as_i64().unwrap(),
            id: uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap(),
            token: project["api_token"].as_str().unwrap().to_owned(),
        }
    }

    async fn raw(&self, request: Request<Body>) -> (StatusCode, axum::http::HeaderMap, String) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let (status, headers) = (response.status(), response.headers().clone());
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        (
            status,
            headers,
            String::from_utf8_lossy(&bytes).into_owned(),
        )
    }

    async fn call(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie);
        let request = match body {
            Some(body) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(body.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        let (status, _, text) = self.raw(request).await;
        (status, serde_json::from_str(&text).unwrap_or(Value::Null))
    }

    /// Runs `sql` on the database as is.
    async fn sql(&self, sql: &str) {
        toasty::sql::statement(sql)
            .exec(&mut self.db.clone())
            .await
            .unwrap();
    }

    async fn get(&self, path: &str) -> Value {
        let (status, body) = self.call(Method::GET, path, None).await;
        assert_eq!(status, StatusCode::OK, "{path}: {body}");
        body
    }

    /// Creates a survey; panics unless it's created.
    async fn create(&self, project: &Project, body: Value) -> Value {
        let (status, survey) = self
            .call(Method::POST, &project.surveys(), Some(body))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{survey}");
        survey
    }

    async fn patch(&self, project: &Project, id: &str, body: Value) -> (StatusCode, Value) {
        self.call(Method::PATCH, &project.survey(id), Some(body))
            .await
    }

    async fn action(&self, project: &Project, id: &str, action: &str) -> (StatusCode, Value) {
        let path = format!("{}{action}/", project.survey(id));
        self.call(Method::POST, &path, None).await
    }

    /// What an SDK fetches from `/api/surveys/`.
    async fn public(&self, token: &str) -> Value {
        let (status, _, text) = self
            .raw(
                Request::get(format!("/api/surveys/?token={token}"))
                    .body(Body::empty())
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        serde_json::from_str(&text).unwrap()
    }

    async fn count(&self, sql: &str) -> i64 {
        let rows = toasty::sql::query(sql)
            .column_types([Type::I64])
            .exec(&mut self.db.clone())
            .await
            .unwrap();
        match rows.first() {
            Some(Sql::Record(record)) => match record.fields.first() {
                Some(Sql::I64(count)) => *count,
                other => panic!("{other:?}"),
            },
            other => panic!("{other:?}"),
        }
    }

    /// Sends `events` through `/batch/` and waits until the writer stored `stored` events in all.
    async fn ingest(&self, project: &Project, events: Vec<Value>, stored: i64) {
        let body = json!({ "api_key": project.token, "batch": events }).to_string();
        let (status, _, text) = self
            .raw(
                Request::post("/batch/")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(body))
                    .unwrap(),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{text}");
        for _ in 0..6_000 {
            if self.count("SELECT count(*) FROM events").await >= stored {
                return;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("the writer didn't store {stored} events");
    }
}

/// A survey event at `minute` after [`T0`].
fn event(name: &str, who: &str, survey: &str, minute: i64, properties: Value) -> Value {
    let mut properties = properties.as_object().cloned().unwrap_or_default();
    properties.insert("$survey_id".into(), json!(survey));
    let time = jiff::Timestamp::from_millisecond(T0 + minute * 60_000).unwrap();
    json!({
        "event": name,
        "distinct_id": who,
        "uuid": uuid::Uuid::now_v7(),
        "timestamp": time.to_string(),
        "properties": properties,
    })
}

fn feedback(name: &str) -> Value {
    json!({
        "name": name,
        "type": "popover",
        "description": "Internal note",
        "questions": [
            { "type": "rating", "question": "How was checkout?", "display": "number", "scale": 5 },
            { "type": "open", "question": "What could be better?", "optional": true },
        ],
    })
}

fn id(survey: &Value) -> String {
    survey["id"].as_str().unwrap().to_owned()
}

fn question_ids(survey: &Value) -> Vec<String> {
    survey["questions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|question| question["id"].as_str().unwrap().to_owned())
        .collect()
}

/// posthog-ios 4.2.1's date rule: `yyyy-MM-dd'T'HH:mm:ss.SSS'Z'` or `yyyy-MM-dd'T'HH:mm:ss'Z'`, nothing else.
fn ios_decodes_date(text: &str) -> bool {
    let bytes = text.as_bytes();
    let digits =
        |range: std::ops::Range<usize>| range.into_iter().all(|at| bytes[at].is_ascii_digit());
    let base = bytes.len() >= 20
        && digits(0..4)
        && bytes[4] == b'-'
        && digits(5..7)
        && bytes[7] == b'-'
        && digits(8..10)
        && bytes[10] == b'T'
        && digits(11..13)
        && bytes[13] == b':'
        && digits(14..16)
        && bytes[16] == b':'
        && digits(17..19);
    base && (bytes.len() == 20 && bytes[19] == b'Z'
        || bytes.len() == 24 && bytes[19] == b'.' && digits(20..23) && bytes[23] == b'Z')
}

/// What posthog-ios 4.2.1 requires of one survey to decode it.
fn ios_decodes(survey: &Value) -> bool {
    let text = |key: &str| survey[key].is_string();
    let dates = ["start_date", "end_date"]
        .iter()
        .all(|key| survey[*key].is_null() || survey[*key].as_str().is_some_and(ios_decodes_date));
    let questions = survey["questions"].as_array().is_some_and(|questions| {
        questions.iter().all(|question| {
            let kind = question["type"].as_str().unwrap_or_default();
            ["open", "link", "rating", "single_choice", "multiple_choice"].contains(&kind)
                && (kind != "rating"
                    || ["number", "emoji"]
                        .contains(&question["display"].as_str().unwrap_or_default())
                        && [2, 3, 5, 7, 10]
                            .contains(&question["scale"].as_i64().unwrap_or_default()))
        })
    });
    text("id")
        && text("name")
        && ["popover", "widget", "api"].contains(&survey["type"].as_str().unwrap_or_default())
        && dates
        && questions
}

#[test]
fn the_ios_date_rule_is_as_strict_as_ios() {
    assert!(ios_decodes_date("2026-12-02T10:00:00.000Z"));
    assert!(ios_decodes_date("2026-12-02T10:00:00Z"));
    for refused in [
        "2026-12-02T10:00:00.5Z",
        "2026-12-02T10:00:00.000000Z",
        "2026-12-02T10:00:00+00:00",
    ] {
        assert!(!ios_decodes_date(refused), "{refused}");
    }
}

#[tokio::test]
async fn surveys_are_created_read_listed_changed_and_deleted() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = setup.create(&project, feedback("Checkout")).await;
    let ids = question_ids(&survey);
    assert!(
        ids.iter().all(|id| uuid::Uuid::parse_str(id).is_ok()),
        "{survey}"
    );
    assert_eq!(
        (
            &survey["schedule"],
            &survey["archived"],
            &survey["start_date"],
            &survey["user_access_level"]
        ),
        (
            &json!("once"),
            &json!(false),
            &Value::Null,
            &json!("editor")
        )
    );
    assert_eq!(
        survey["appearance"],
        json!({ "displayThankYouMessage": true, "thankYouMessageHeader": "Thank you for your feedback!" })
    );
    assert_eq!(survey["created_by"]["email"], "ann@example.com");
    assert_eq!(
        survey["feature_flag_keys"][0],
        json!({ "key": "linked_flag_key", "value": null })
    );
    assert_eq!(setup.get(&project.survey(&id(&survey))).await, survey);

    // Questions sent back without ids keep theirs, as PostHog's carry-over does.
    let mut questions = survey["questions"].clone();
    for question in questions.as_array_mut().unwrap() {
        question.as_object_mut().unwrap().remove("id");
    }
    let (status, changed) = setup
        .patch(
            &project,
            &id(&survey),
            json!({ "name": "Checkout v2", "questions": questions }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(
        (changed["name"].as_str(), question_ids(&changed)),
        (Some("Checkout v2"), ids.clone())
    );

    let (status, body) = setup
        .call(
            Method::POST,
            &project.surveys(),
            Some(feedback("Checkout v2")),
        )
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "type": "validation_error", "code": "unique", "attr": null,
                "detail": "There is already a survey with this name. Use a different name, such as \"Checkout v2 (2)\"." })
        )
    );
    let other = setup.create(&project, feedback("Exit")).await;
    let (status, body) = setup
        .patch(&project, &id(&other), json!({ "name": "Checkout v2" }))
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some(
                "There is already another survey with this name. Use a different name, such as \"Checkout v2 (2)\"."
            )
        )
    );

    let list = setup.get(&project.surveys()).await;
    let names: Vec<&str> = list["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|survey| survey["name"].as_str().unwrap())
        .collect();
    assert_eq!(
        (list["count"].as_i64(), names),
        (Some(2), vec!["Exit", "Checkout v2"])
    );
    let search = setup
        .get(&format!(
            "{}?search=internal%20NOTE&status=draft",
            project.surveys()
        ))
        .await;
    assert_eq!(search["count"], 2);
    let paged = setup.get(&format!("{}?limit=1", project.surveys())).await;
    assert_eq!(paged["results"][0]["name"], "Exit");
    assert!(paged["next"].as_str().unwrap().contains("offset=1"));
    let (status, _) = setup
        .patch(&project, &id(&other), json!({ "archived": true }))
        .await;
    assert_eq!(status, StatusCode::OK);
    let archived = setup
        .get(&format!("{}?archived=true", project.surveys()))
        .await;
    assert_eq!(
        (archived["count"].as_i64(), &archived["results"][0]["name"]),
        (Some(1), &json!("Exit"))
    );

    setup
        .ingest(
            &project,
            vec![event("survey shown", "u1", &id(&survey), 1, json!({}))],
            1,
        )
        .await;
    assert_eq!(setup.count("SELECT count(*) FROM survey_events").await, 1);
    let (status, _) = setup
        .call(Method::DELETE, &project.survey(&id(&survey)), None)
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (status, _) = setup
        .call(Method::GET, &project.survey(&id(&survey)), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(setup.count("SELECT count(*) FROM survey_events").await, 0);
    let (status, _) = setup
        .call(Method::GET, &project.survey("not-a-uuid"), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

/// A delete in steps of 5,000 rows removes all of its survey's rows and no other: exactly one step, and one row more.
#[tokio::test]
async fn a_delete_removes_every_row_step_by_step() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let mut surveys = Vec::new();
    for name in ["Step", "Step and one", "Kept"] {
        surveys.push(id(&setup.create(&project, feedback(name)).await));
    }
    let mut stored = 0;
    for (survey, rows) in surveys.iter().zip([5_000, 5_001, 1]) {
        let events = (0..rows)
            .map(|at| event("survey sent", &format!("u{at}"), survey, 1, json!({})))
            .collect();
        stored += rows;
        setup.ingest(&project, events, stored).await;
        let survey_id = uuid::Uuid::parse_str(survey).unwrap();
        let archived: Vec<String> = (0..rows)
            .map(|_| {
                format!(
                    "(X'{}', X'{}', X'{}', 0)",
                    hex(project.id.as_bytes()),
                    hex(survey_id.as_bytes()),
                    hex(uuid::Uuid::now_v7().as_bytes())
                )
            })
            .collect();
        setup
            .sql(&format!(
                "INSERT INTO survey_archived_responses (project_id, survey_id, response_uuid, archived_at_ms) VALUES {}",
                archived.join(", ")
            ))
            .await;
    }
    for survey in &surveys[..2] {
        let (status, _) = setup
            .call(Method::DELETE, &project.survey(survey), None)
            .await;
        assert_eq!(status, StatusCode::NO_CONTENT);
    }
    assert_eq!(
        setup.count("SELECT count(*) FROM survey_events").await,
        1,
        "only the kept survey's row is left"
    );
    for table in ["survey_submissions", "survey_archived_responses"] {
        assert_eq!(
            setup.count(&format!("SELECT count(*) FROM {table}")).await,
            1,
            "{table}: only the kept survey's row is left"
        );
    }
    let (status, _) = setup
        .call(Method::DELETE, &project.survey(&surveys[0]), None)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND, "deleted once");
}

#[tokio::test]
async fn surveys_ios_cannot_decode_are_refused() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let question =
        |question: Value| json!({ "name": "x", "type": "popover", "questions": [question] });
    for (body, attr, detail) in [
        (
            json!({ "name": "x", "type": "bogus", "questions": [] }),
            "type",
            None,
        ),
        (
            json!({ "name": "x", "type": "external_survey" }),
            "type",
            Some("Oxtrail doesn't serve hosted surveys (external_survey) yet."),
        ),
        (
            question(json!({ "type": "matrix", "question": "q" })),
            "questions.0",
            None,
        ),
        (
            question(json!({ "type": "rating", "question": "q", "display": "number", "scale": 4 })),
            "questions.0",
            None,
        ),
        (
            question(json!({ "type": "rating", "question": "q", "display": "emoji", "scale": 10 })),
            "questions.0",
            None,
        ),
        (
            question(json!({ "type": "rating", "question": "q", "scale": 5 })),
            "questions.0",
            None,
        ),
        (
            question(json!({ "type": "single_choice", "question": "q" })),
            "questions.0",
            None,
        ),
        (
            question(json!({ "type": "open", "question": "<script>alert(1)</script>" })),
            "questions.0",
            None,
        ),
        (
            question(json!({ "type": "link", "question": "q", "link": "javascript:alert(1)" })),
            "questions.0",
            None,
        ),
        (
            json!({ "name": "x", "type": "popover", "conditions": { "actions": { "values": [{ "id": 1 }] } } }),
            "conditions.actions",
            None,
        ),
        (
            json!({ "name": "x", "type": "popover", "conditions": { "seenSurveyWaitPeriodInDays": 1.5 } }),
            "conditions.seenSurveyWaitPeriodInDays",
            None,
        ),
        (
            json!({ "name": "x", "type": "popover", "schedule": "recurring" }),
            "schedule",
            Some("Oxtrail doesn't repeat surveys yet: schedule may be once or always."),
        ),
        (
            json!({ "name": "x", "type": "popover", "linked_flag_id": 3 }),
            "linked_flag_id",
            None,
        ),
        (json!({ "name": " ", "type": "popover" }), "name", None),
        (
            json!({ "type": "popover" }),
            "name",
            Some("This field is required."),
        ),
    ] {
        let (status, refused) = setup
            .call(Method::POST, &project.surveys(), Some(body.clone()))
            .await;
        assert_eq!(
            (status, refused["attr"].as_str()),
            (StatusCode::BAD_REQUEST, Some(attr)),
            "{body}: {refused}"
        );
        if let Some(detail) = detail {
            assert_eq!(refused["detail"], detail);
        }
    }
    assert_eq!(setup.get(&project.surveys()).await["count"], 0);

    // PostHog refuses shuffling questions that branch, whichever request brings the two together.
    let branching = json!({ "name": "Branching", "type": "popover", "questions": [
        { "type": "open", "question": "q1", "branching": { "type": "end" } },
        { "type": "open", "question": "q2" },
    ] });
    let mut shuffled = branching.clone();
    shuffled["appearance"] = json!({ "shuffleQuestions": true });
    let (status, refused) = setup
        .call(Method::POST, &project.surveys(), Some(shuffled))
        .await;
    assert_eq!(
        (status, &refused["attr"]),
        (StatusCode::BAD_REQUEST, &Value::Null)
    );
    assert_eq!(
        refused["detail"],
        "Question shuffling and question branching cannot be used together. Please disable one of these features."
    );
    let survey = setup.create(&project, branching).await;
    let (status, _) = setup
        .patch(
            &project,
            &id(&survey),
            json!({ "appearance": { "shuffleQuestions": true } }),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // A new base language can't be one the survey is already translated into.
    let translated = setup
        .create(
            &project,
            json!({ "name": "Translated", "type": "popover", "translations": { "fr": { "name": "Traduit" } } }),
        )
        .await;
    let (status, refused) = setup
        .patch(&project, &id(&translated), json!({ "base_language": "FR" }))
        .await;
    assert_eq!(
        (status, refused["attr"].as_str(), refused["code"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("base_language"),
            Some("translation_language_matches_base")
        )
    );
}

#[tokio::test]
async fn launch_stop_and_archive_follow_posthog() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    let (status, launched) = setup.action(&project, &survey, "launch").await;
    assert_eq!(status, StatusCode::OK, "{launched}");
    let started = launched["start_date"].clone();
    assert!(started.is_string() && launched["end_date"].is_null());
    let (_, again) = setup.action(&project, &survey, "launch").await;
    assert_eq!(
        again["start_date"], started,
        "a running survey launches once"
    );

    let (status, stopped) = setup.action(&project, &survey, "stop").await;
    assert_eq!(status, StatusCode::OK);
    let ended = stopped["end_date"].clone();
    assert!(ended.is_string());
    let (_, again) = setup.action(&project, &survey, "stop").await;
    assert_eq!(again["end_date"], ended, "a stopped survey stops once");
    let (status, body) = setup.action(&project, &survey, "launch").await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("Cannot launch a survey with end_date in the past. Extend the end_date first.")
        )
    );
    let (_, resumed) = setup
        .patch(&project, &survey, json!({ "end_date": null }))
        .await;
    assert_eq!(
        (&resumed["start_date"], &resumed["end_date"]),
        (&started, &Value::Null)
    );

    setup
        .patch(&project, &survey, json!({ "archived": true }))
        .await;
    let (status, body) = setup.action(&project, &survey, "launch").await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("Cannot launch an archived survey. Unarchive it first.")
        )
    );
    let (status, body) = setup.action(&project, &survey, "stop").await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("Cannot stop an archived survey. Unarchive it first if needed.")
        )
    );
    let (status, _) = setup
        .action(&project, "0193a9c2-6c1e-7d3a-9f00-3b1c2d4e5f60", "launch")
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn running_surveys_keep_what_the_sdks_show() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = setup.create(&project, feedback("Checkout")).await;
    let survey_id = id(&survey);
    setup.action(&project, &survey_id, "launch").await;
    let changed_questions = json!([{ "type": "open", "question": "Anything else?" }]);
    let (status, body) = setup
        .patch(
            &project,
            &survey_id,
            json!({ "questions": changed_questions }),
        )
        .await;
    assert_eq!(
        (status, body["attr"].as_str()),
        (StatusCode::BAD_REQUEST, Some("questions")),
        "{body}"
    );
    let (status, body) = setup
        .patch(&project, &survey_id, json!({ "type": "widget" }))
        .await;
    assert_eq!(
        (status, body["attr"].as_str()),
        (StatusCode::BAD_REQUEST, Some("type"))
    );
    let (status, body) = setup
        .patch(&project, &survey_id, json!({
            "name": "Checkout (running)", "description": "d", "appearance": { "backgroundColor": "#fff" },
            "questions": survey["questions"], "type": "popover", "responses_limit": 10,
        }))
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "sending what is stored changes nothing locked: {body}"
    );

    setup.action(&project, &survey_id, "stop").await;
    let (status, body) = setup
        .patch(
            &project,
            &survey_id,
            json!({ "questions": changed_questions }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    let ids = question_ids(&body);
    setup
        .ingest(
            &project,
            vec![event(
                "survey sent",
                "u1",
                &survey_id,
                1,
                json!({ "$survey_response": "Fast" }),
            )],
            1,
        )
        .await;
    let (status, body) = setup
        .patch(
            &project,
            &survey_id,
            json!({ "questions": [{ "type": "open", "question": "New?" }] }),
        )
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some(
                "This survey has responses, so its questions can't change: their answers would no longer match. Create a new survey to ask other questions."
            )
        )
    );
    assert_eq!(
        question_ids(&setup.get(&project.survey(&survey_id)).await),
        ids
    );
}

#[tokio::test]
async fn the_sdks_fetch_running_surveys_in_order() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let draft = setup.create(&project, feedback("Draft")).await;
    let first = id(&setup.create(&project, feedback("First")).await);
    let second = id(&setup.create(&project, feedback("Second")).await);
    let archived = id(&setup.create(&project, feedback("Archived")).await);
    let stopped = id(&setup.create(&project, feedback("Stopped")).await);
    for (survey, start) in [
        (&second, "2026-02-02T10:00:00.5Z"),
        (&first, START),
        (&archived, START),
        (&stopped, START),
    ] {
        let (status, body) = setup
            .patch(&project, survey, json!({ "start_date": start }))
            .await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    setup
        .patch(&project, &archived, json!({ "archived": true }))
        .await;
    setup.action(&project, &stopped, "stop").await;

    let surveys = setup.public(&project.token).await["surveys"].clone();
    let names: Vec<&str> = surveys
        .as_array()
        .unwrap()
        .iter()
        .map(|survey| survey["name"].as_str().unwrap())
        .collect();
    assert_eq!(names, ["First", "Second"]);
    let second_survey = &surveys[1];
    assert_eq!(second_survey["start_date"], "2026-02-02T10:00:00.500Z");
    assert!(
        second_survey.get("description").is_none() && second_survey.get("translations").is_none()
    );
    assert_eq!(
        (
            &second_survey["end_date"],
            &second_survey["schedule"],
            &second_survey["linked_flag_key"]
        ),
        (&Value::Null, &json!("once"), &Value::Null)
    );
    assert!(
        surveys.as_array().unwrap().iter().all(ios_decodes),
        "{surveys}"
    );
    assert!(!surveys.to_string().contains(draft["id"].as_str().unwrap()));

    let request = |method: Method, uri: &str| {
        Request::builder()
            .method(method)
            .uri(uri)
            .body(Body::empty())
            .unwrap()
    };
    let (status, _, text) = setup.raw(request(Method::GET, "/api/surveys/")).await;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::UNAUTHORIZED, "Token not provided")
    );
    let (status, _, text) = setup
        .raw(request(Method::GET, "/api/surveys/?token=bad%20token"))
        .await;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::BAD_REQUEST, "Invalid token format")
    );
    let (status, _, text) = setup
        .raw(request(
            Method::GET,
            &format!("/api/surveys/?token={}", "a".repeat(201)),
        ))
        .await;
    assert_eq!(
        (status, text.as_str()),
        (StatusCode::BAD_REQUEST, "Token too long")
    );
    assert_eq!(setup.public("phc_unknown").await, json!({ "surveys": [] }));
    let preflight = Request::builder()
        .method(Method::OPTIONS)
        .uri("/api/surveys/")
        .header(header::ORIGIN, "https://shop.example")
        .header(header::ACCESS_CONTROL_REQUEST_METHOD, "GET")
        .body(Body::empty())
        .unwrap();
    let (status, headers, _) = setup.raw(preflight).await;
    assert!(status.is_success(), "{status}");
    assert_eq!(
        headers[header::ACCESS_CONTROL_ALLOW_ORIGIN],
        "https://shop.example"
    );
    let form = Request::post("/api/surveys")
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .body(Body::from(format!("token={}", project.token)))
        .unwrap();
    let (status, _, text) = setup.raw(form).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_str::<Value>(&text).unwrap()["surveys"],
        surveys
    );
    let padded = |bytes: usize| {
        let mut body = format!("token={}&pad=", project.token);
        body.push_str(&"a".repeat(bytes - body.len()));
        Request::post("/api/surveys/")
            .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
            .body(Body::from(body))
            .unwrap()
    };
    let (status, _, text) = setup
        .raw(padded(oxtrail::surveys::public::MAX_BODY_BYTES))
        .await;
    assert_eq!(status, StatusCode::OK, "{text}");
    let (status, _, text) = setup
        .raw(padded(oxtrail::surveys::public::MAX_BODY_BYTES + 1))
        .await;
    assert_eq!(status, StatusCode::PAYLOAD_TOO_LARGE, "{text}");
    let by_api_key = format!("/api/surveys/?api_key={}", project.token);
    let (status, _, text) = setup.raw(request(Method::GET, &by_api_key)).await;
    assert_eq!(
        (
            status,
            serde_json::from_str::<Value>(&text).unwrap()["surveys"].clone()
        ),
        (StatusCode::OK, surveys)
    );
    let (status, _, text) = setup.raw(request(Method::HEAD, &by_api_key)).await;
    assert_eq!((status, text.as_str()), (StatusCode::OK, ""));
}

#[tokio::test]
async fn remote_config_serves_surveys_once_opted_in() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let config_path = format!("/array/{}/config", project.token);
    let config = || async {
        serde_json::from_str::<Value>(
            &setup
                .raw(Request::get(&config_path).body(Body::empty()).unwrap())
                .await
                .2,
        )
        .unwrap()
    };
    let flags_at = |path: &'static str| {
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .body(Body::from(
                json!({ "token": project.token, "distinct_id": "u1" }).to_string(),
            ))
            .unwrap();
        let setup = &setup;
        async move { serde_json::from_str::<Value>(&setup.raw(request).await.2).unwrap() }
    };
    let flags = || flags_at("/flags/?v=2&config=true");
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    setup.action(&project, &survey, "launch").await;
    assert_eq!(
        config().await["surveys"],
        false,
        "off until the project opts in"
    );

    let (status, body) = setup
        .call(
            Method::PATCH,
            &format!("/api/projects/{}/", project.number),
            Some(json!({ "surveys_opt_in": true })),
        )
        .await;
    assert_eq!(
        (status, &body["surveys_opt_in"]),
        (StatusCode::OK, &json!(true))
    );
    let served = setup.public(&project.token).await["surveys"].clone();
    assert_eq!(served.as_array().unwrap().len(), 1);
    assert_eq!(config().await["surveys"], served);
    assert_eq!(
        config().await["sessionRecording"],
        false,
        "the rest of the config is kept"
    );
    assert_eq!(flags().await["surveys"], served);
    let with_config = [
        ("/flags/", "flags"),
        ("/flags/?v=1&config=true", "featureFlagPayloads"),
        ("/decide/", "featureFlags"),
        ("/decide/?v=2", "featureFlags"),
        ("/decide/?v=3", "featureFlagPayloads"),
        ("/decide/?v=4", "flags"),
    ];
    for (path, flags_key) in with_config {
        let answer = flags_at(path).await;
        assert_eq!(answer["surveys"], served, "{path}");
        assert_eq!(answer["hasFeatureFlags"], false, "{path}");
        assert!(answer.get(flags_key).is_some(), "{path}: {answer}");
    }
    for path in ["/flags/?v=2", "/flags/?v=1"] {
        assert!(flags_at(path).await.get("surveys").is_none(), "{path}");
    }
    let (status, _) = setup
        .call(
            Method::POST,
            &format!("/api/projects/{}/feature_flags/", project.number),
            Some(json!({
                "key": "beta",
                "filters": { "groups": [{ "properties": [], "rollout_percentage": 100 }] },
            })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let answer = flags().await;
    assert_eq!(
        (
            &answer["flags"]["beta"]["enabled"],
            &answer["hasFeatureFlags"]
        ),
        (&json!(true), &json!(true)),
        "{answer}"
    );
    assert_eq!(answer["surveys"], served, "flags and surveys in one answer");
    assert_eq!(config().await["hasFeatureFlags"], true);
    assert_eq!(config().await["surveys"], served);
    let script = setup
        .raw(
            Request::get(format!("/array/{}/config.js", project.token))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .2;
    assert!(
        script.contains(&format!("\"surveys\":{served}")),
        "{script}"
    );

    setup.action(&project, &survey, "stop").await;
    assert_eq!(config().await["surveys"], false, "no running survey");
    assert_eq!(flags().await["surveys"], false);
}

#[tokio::test]
async fn intake_keeps_survey_rows_and_the_last_seen_date() {
    let setup = Setup::new().await;
    let (project, other) = (setup.project("Shop").await, setup.project("Blog").await);
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    let foreign = id(&setup.create(&other, feedback("Elsewhere")).await);
    let repeated = event(
        "survey sent",
        "u1",
        &survey,
        3,
        json!({
            "$survey_submission_id": "s1", "$survey_response": 4, "$set": { format!("$survey_responded/{survey}"): true },
            "$survey_response_2": "no third question", "$survey_response_k99": "no question reads this",
        }),
    );
    let first_shown = event("survey shown", "u1", &survey, 1, json!({}));
    setup
        .ingest(
            &project,
            vec![
                first_shown.clone(),
                event("survey shown", "u1", &survey, 2, json!({})),
                event(
                    "survey shown",
                    "u2",
                    &survey,
                    2,
                    json!({ "$set": { "$survey_last_seen_date": "mine" } }),
                ),
                repeated.clone(),
                event("survey shown", "u3", "not-a-uuid", 4, json!({})),
                event("survey shown", "u3", &foreign, 4, json!({})),
            ],
            6,
        )
        .await;
    setup
        .ingest(
            &project,
            vec![
                repeated,
                first_shown,
                event("$pageview", "u1", &survey, 5, json!({})),
            ],
            7,
        )
        .await;
    assert_eq!(
        setup.count("SELECT count(*) FROM survey_events").await,
        4,
        "the repeated uuids and the bad ids add none"
    );
    assert_eq!(
        setup
            .count(r#"SELECT count(*) FROM survey_events WHERE kind = 'sent' AND answers = '{"$survey_response":4}'"#)
            .await,
        1,
        "only the answers a question reads are kept"
    );
    let persons = setup
        .get(&format!("/api/projects/{}/persons/", project.number))
        .await;
    let person = |distinct_id: &str| {
        persons["results"]
            .as_array()
            .unwrap()
            .iter()
            .find(|person| {
                person["distinct_ids"]
                    .as_array()
                    .unwrap()
                    .contains(&json!(distinct_id))
            })
            .unwrap()["properties"]
            .clone()
    };
    let u1 = person("u1");
    assert_eq!(
        u1["$survey_last_seen_date"], "2026-01-01T00:02:00.000Z",
        "the repeated first `survey shown` sets nothing"
    );
    assert_eq!(u1[format!("$survey_responded/{survey}")], true);
    assert_eq!(
        person("u2")["$survey_last_seen_date"],
        "mine",
        "the event's own $set wins"
    );
    let mut kept = Vec::new();
    for who in ["u1", "u2"] {
        let rows = toasty::sql::query(format!(
            "SELECT json_extract(properties, '$.\"$set\".\"$survey_last_seen_date\"') FROM events \
             WHERE event = 'survey shown' AND distinct_id = '{who}' ORDER BY timestamp_ms"
        ))
        .column_types([Type::String])
        .exec(&mut setup.db.clone())
        .await
        .unwrap();
        for row in rows {
            if let Sql::Record(record) = row
                && let Some(Sql::String(date)) = record.fields.first()
            {
                kept.push(date.clone());
            }
        }
    }
    assert_eq!(
        kept,
        [
            "2026-01-01T00:01:00.000Z",
            "2026-01-01T00:02:00.000Z",
            "mine"
        ],
        "each stored `survey shown` keeps the date in its own $set, as PostHog's"
    );
}

/// Shown to a, b, c; a sends twice in one submission, dismisses later; b dismisses; c answers and dismisses.
async fn answered(setup: &Setup, project: &Project) -> String {
    let survey = id(&setup.create(project, feedback("Checkout")).await);
    let (status, body) = setup
        .patch(project, &survey, json!({ "start_date": START }))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    setup
        .ingest(project, vec![
            event("survey sent", "a", &survey, -5, json!({ "$survey_response": 1 })),
            event("survey shown", "a", &survey, 1, json!({})),
            event("survey shown", "b", &survey, 1, json!({})),
            event("survey shown", "c", &survey, 1, json!({})),
            event("survey sent", "a", &survey, 2, json!({
                "$survey_submission_id": "s1", "$survey_response": 4, "$survey_response_1": "Fast", "$browser": "Firefox",
                "$survey_completed": false,
            })),
            event("survey sent", "a", &survey, 3, json!({
                "$survey_submission_id": "s1", "$survey_response": 5, "$survey_response_1": "", "$browser": "Chrome",
                "$session_id": "session-a",
            })),
            event("survey dismissed", "b", &survey, 4, json!({})),
            event("survey dismissed", "c", &survey, 5, json!({
                "$survey_submission_id": "s2", "$survey_response": "2", "$survey_partially_completed": true,
            })),
            event("survey dismissed", "a", &survey, 6, json!({})),
        ], 9)
        .await;
    survey
}

#[tokio::test]
async fn stats_follow_posthog() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = answered(&setup, &project).await;
    let stats = setup
        .get(&format!(
            "{}stats/?include_per_question_stats=true",
            project.survey(&survey)
        ))
        .await;
    let entry = |name: &str, key: &str| stats["stats"][name][key].clone();
    assert_eq!(
        [
            entry("survey shown", "total_count"),
            entry("survey shown", "unique_persons"),
            entry("survey shown", "total_count_only_seen")
        ],
        [json!(3), json!(3), json!(0)]
    );
    assert_eq!(
        [
            entry("survey sent", "total_count"),
            entry("survey sent", "unique_persons")
        ],
        [json!(2), json!(2)],
        "the latest event of each submission, the partial dismissal included; the one before the start left out"
    );
    assert_eq!(
        [
            entry("survey dismissed", "total_count"),
            entry("survey dismissed", "unique_persons")
        ],
        [json!(2), json!(1)],
        "a dismissed and responded, so only b counts"
    );
    assert_eq!(entry("survey sent", "first_seen"), "2026-01-01T00:03:00Z");
    assert_eq!(
        stats["rates"],
        json!({ "response_rate": 66.67, "dismissal_rate": 66.67, "unique_users_response_rate": 66.67, "unique_users_dismissal_rate": 33.33 })
    );
    assert_eq!(
        (&stats["survey_id"], &stats["start_date"]),
        (&json!(survey), &json!("2026-01-01T00:00:00Z"))
    );
    let rating = &stats["per_question_stats"][0];
    assert_eq!(
        (&rating["distribution"], &rating["average"]),
        (&json!({ "5": 1, "2": 1 }), &json!(3.5))
    );
    assert_eq!(
        stats["per_question_stats"][1]["response_count"], 1,
        "the latest non-empty answer: Fast"
    );

    let windowed = setup
        .get(&format!(
            "{}stats/?date_from=2026-01-01T00:04:00Z",
            project.survey(&survey)
        ))
        .await;
    assert_eq!(windowed["stats"]["survey shown"]["total_count"], 0);
    assert_eq!(windowed["stats"]["survey dismissed"]["total_count"], 2);
    let (status, body) = setup
        .call(
            Method::GET,
            &format!("{}stats/?date_from=soon", project.survey(&survey)),
            None,
        )
        .await;
    assert_eq!(
        (status, body["attr"].as_str()),
        (StatusCode::BAD_REQUEST, Some("date_from"))
    );
    let (status, body) = setup
        .call(
            Method::GET,
            &format!(
                "{}stats/?date_from=2026-02-01&date_to=2026-01-01",
                project.survey(&survey)
            ),
            None,
        )
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("date_from must be before date_to")
        )
    );

    let global = setup.get(&format!("{}stats/", project.surveys())).await;
    assert_eq!(
        global["stats"]["survey sent"]["total_count"], 3,
        "no clamp: the early response counts too"
    );
    setup
        .patch(&project, &survey, json!({ "archived": true }))
        .await;
    assert_eq!(
        setup.get(&format!("{}stats/", project.surveys())).await,
        json!({ "stats": {}, "rates": { "response_rate": 0.0, "dismissal_rate": 0.0, "unique_users_response_rate": 0.0, "unique_users_dismissal_rate": 0.0 } })
    );
}

#[tokio::test]
async fn responses_are_one_row_per_submission() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = answered(&setup, &project).await;
    let stored = setup.get(&project.survey(&survey)).await;
    let ids = question_ids(&stored);
    let page = setup
        .get(&format!("{}responses/", project.survey(&survey)))
        .await;
    let rows = page["results"].as_array().unwrap();
    assert_eq!(
        rows.len(),
        2,
        "since defaults to the start, as PostHog's: {page}"
    );
    assert_eq!(rows[0]["person"]["name"], "c", "{page}");
    assert!(rows[0]["person"]["id"].is_string(), "{page}");
    assert_eq!(
        (&rows[0]["outcome"], &rows[0]["answers"][0]["answer"]),
        (&json!("dismissed"), &json!("2"))
    );
    let a = &rows[1];
    assert_eq!(
        (
            &a["outcome"],
            &a["session_id"],
            &a["extra"]["browser"],
            &a["submitted_at"]
        ),
        (
            &json!("completed"),
            &json!("session-a"),
            &json!("Chrome"),
            &json!("2026-01-01T00:03:00Z")
        )
    );
    assert_eq!(
        a["answers"],
        json!([
            { "question_id": ids[0], "question_index": 0, "question_text": "How was checkout?", "question_type": "rating", "answer": "5" },
            { "question_id": ids[1], "question_index": 1, "question_text": "What could be better?", "question_type": "open", "answer": "Fast" },
        ])
    );
    let early = setup
        .get(&format!(
            "{}responses/?since=2025-12-31T00:00:00Z",
            project.survey(&survey)
        ))
        .await;
    assert_eq!(
        early["results"][2]["submitted_at"], "2025-12-31T23:55:00Z",
        "since reaches before the start: {early}"
    );

    let scored = setup
        .get(&format!(
            "{}responses/?question_id={}&score_gte=4",
            project.survey(&survey),
            ids[0]
        ))
        .await;
    assert_eq!(scored["results"].as_array().unwrap().len(), 1);
    let (status, body) = setup
        .call(
            Method::GET,
            &format!("{}responses/?score_gte=4", project.survey(&survey)),
            None,
        )
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("score_lte and score_gte require question_id to be specified")
        )
    );
    let first = setup
        .get(&format!("{}responses/?limit=1", project.survey(&survey)))
        .await;
    assert_eq!(
        (
            &first["has_more"],
            first["results"].as_array().unwrap().len()
        ),
        (&json!(true), 1)
    );
    assert!(first["next"].as_str().unwrap().contains("offset=1"));
    let count = setup
        .get(&format!("{}responses_count/", project.surveys()))
        .await;
    assert_eq!(
        count,
        json!({ survey.clone(): 2 }),
        "submissions since the first launch, as PostHog's"
    );
    assert_eq!(
        setup
            .get(&format!(
                "{}archived-response-uuids/",
                project.survey(&survey)
            ))
            .await,
        json!([])
    );
}

#[tokio::test]
async fn the_responses_limit_ends_the_survey() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let mut body = feedback("Checkout");
    body["responses_limit"] = json!(2);
    let survey = id(&setup.create(&project, body).await);
    setup
        .patch(&project, &survey, json!({ "start_date": START }))
        .await;
    assert_eq!(
        setup.public(&project.token).await["surveys"]
            .as_array()
            .unwrap()
            .len(),
        1
    );
    let sent = |who: &str, minute: i64| {
        event(
            "survey sent",
            who,
            &survey,
            minute,
            json!({ "$survey_response": 5 }),
        )
    };
    let again = |minute: i64| {
        let mut event = sent("a", minute);
        event["properties"]["$survey_submission_id"] = json!("s-a");
        event
    };
    setup.ingest(&project, vec![again(1)], 1).await;
    setup.ingest(&project, vec![again(2), again(3)], 3).await;
    assert!(
        setup.get(&project.survey(&survey)).await["end_date"].is_null(),
        "one submission sent three times counts once"
    );
    setup.ingest(&project, vec![sent("b", 4)], 4).await;
    let ended = setup.get(&project.survey(&survey)).await;
    assert!(ended["end_date"].is_string(), "{ended}");
    assert_eq!(ended["responses_limit"], Value::Null);
    // The writer forgets the kept payload just after its commit, which the stored events show first.
    let mut served = setup.public(&project.token).await["surveys"].clone();
    for _ in 0..1_000 {
        if served == json!([]) {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
        served = setup.public(&project.token).await["surveys"].clone();
    }
    assert_eq!(served, json!([]), "the SDKs no longer get it");
}

#[tokio::test]
async fn projects_see_only_their_own_surveys() {
    let setup = Setup::new().await;
    let (a, b) = (setup.project("A").await, setup.project("B").await);
    let survey = id(&setup.create(&a, feedback("Checkout")).await);
    setup
        .patch(&a, &survey, json!({ "start_date": START }))
        .await;
    for (method, path) in [
        (Method::GET, b.survey(&survey)),
        (Method::PATCH, b.survey(&survey)),
        (Method::DELETE, b.survey(&survey)),
        (Method::POST, format!("{}launch/", b.survey(&survey))),
        (Method::POST, format!("{}stop/", b.survey(&survey))),
        (Method::GET, format!("{}stats/", b.survey(&survey))),
        (Method::GET, format!("{}responses/", b.survey(&survey))),
    ] {
        let body = (method == Method::PATCH).then(|| json!({ "name": "taken" }));
        let (status, _) = setup.call(method, &path, body).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
    }
    assert_eq!(setup.get(&b.surveys()).await["count"], 0);
    let current = |token: &str| format!("/api/projects/@current/surveys/?token={token}");
    assert_eq!(
        setup.get(&current(&b.token)).await["count"],
        0,
        "@current is B"
    );
    assert_eq!(
        setup.get(&current(&a.token)).await["results"][0]["id"],
        survey.as_str(),
        "@current is A"
    );
    assert_eq!(setup.public(&b.token).await, json!({ "surveys": [] }));
    setup
        .ingest(
            &b,
            vec![event(
                "survey sent",
                "x",
                &survey,
                1,
                json!({ "$survey_response": 1 }),
            )],
            1,
        )
        .await;
    assert_eq!(
        setup.count("SELECT count(*) FROM survey_events").await,
        0,
        "B's event names A's survey: no row"
    );
    assert_eq!(
        setup
            .get(&format!(
                "{}responses_count/?survey_ids={survey}",
                b.surveys()
            ))
            .await,
        json!({})
    );
    assert_eq!(
        setup.get(&format!("{}responses/", a.survey(&survey))).await["results"],
        json!([])
    );
    assert_eq!(setup.get(&a.survey(&survey)).await["name"], "Checkout");
}

#[tokio::test]
async fn bounds_hold_at_their_value_and_refuse_one_past() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let refused = |status: StatusCode, body: &Value, attr: Option<&str>| {
        assert_eq!(
            (status, body["attr"].as_str()),
            (StatusCode::BAD_REQUEST, attr),
            "{body}"
        );
    };
    let open = |count: usize| -> Vec<Value> {
        (0..count)
            .map(|at| json!({ "type": "open", "question": format!("q{at}") }))
            .collect()
    };
    let choices = |count: usize| json!([{ "type": "single_choice", "question": "q", "choices": (0..count).map(|at| at.to_string()).collect::<Vec<_>>() }]);
    let text = |name: &str, question: String, id: String| json!({ "name": name, "type": "api", "questions": [{ "id": id, "type": "open", "question": question }] });
    let languages = |count: usize, key: &str| -> Value {
        (0..count)
            .map(|at| (format!("fr-a{at:02}"), json!({ key: "t" })))
            .collect::<serde_json::Map<_, _>>()
            .into()
    };
    // Events named `e0…` when `key` is set, else device types `e0…`.
    let listed = |count: usize, key: &str| -> Value {
        (0..count)
            .map(|at| match key {
                "" => json!(format!("e{at}")),
                key => json!({ key: format!("e{at}") }),
            })
            .collect()
    };
    for (body, attr) in [
        (json!({ "name": "n".repeat(400), "type": "api" }), None),
        (
            json!({ "name": "n".repeat(401), "type": "api" }),
            Some("name"),
        ),
        (
            json!({ "name": "d1", "type": "api", "description": "d".repeat(10_000) }),
            None,
        ),
        (
            json!({ "name": "d2", "type": "api", "description": "d".repeat(10_001) }),
            Some("description"),
        ),
        (
            json!({ "name": "q1", "type": "api", "questions": open(50) }),
            None,
        ),
        (
            json!({ "name": "q2", "type": "api", "questions": open(51) }),
            Some("questions"),
        ),
        (
            json!({ "name": "c1", "type": "api", "questions": choices(100) }),
            None,
        ),
        (
            json!({ "name": "c2", "type": "api", "questions": choices(101) }),
            Some("questions.0"),
        ),
        (
            json!({ "name": "l1", "type": "api", "responses_limit": 100_000 }),
            None,
        ),
        (
            json!({ "name": "l2", "type": "api", "responses_limit": 100_001 }),
            Some("responses_limit"),
        ),
        (text("t1", "x".repeat(5_000), "q".into()), None),
        (
            text("t2", "x".repeat(5_001), "q".into()),
            Some("questions.0"),
        ),
        (text("i1", "q".into(), "i".repeat(100)), None),
        (text("i2", "q".into(), "i".repeat(101)), Some("questions.0")),
        (
            json!({ "name": "s1", "type": "api", "translations": languages(50, "name") }),
            None,
        ),
        (
            json!({ "name": "s2", "type": "api", "translations": languages(51, "name") }),
            Some("translations"),
        ),
        (
            json!({ "name": "u1", "type": "api", "questions": [{ "type": "open", "question": "q", "translations": languages(50, "question") }] }),
            None,
        ),
        (
            json!({ "name": "u2", "type": "api", "questions": [{ "type": "open", "question": "q", "translations": languages(51, "question") }] }),
            Some("questions.0"),
        ),
        (
            json!({ "name": "e1", "type": "popover", "conditions": { "events": { "values": listed(50, "name") } } }),
            None,
        ),
        (
            json!({ "name": "e2", "type": "popover", "conditions": { "events": { "values": listed(51, "name") } } }),
            Some("conditions.events"),
        ),
        (
            json!({ "name": "v1", "type": "popover", "conditions": { "deviceTypes": listed(50, "") } }),
            None,
        ),
        (
            json!({ "name": "v2", "type": "popover", "conditions": { "deviceTypes": listed(51, "") } }),
            Some("conditions.deviceTypes"),
        ),
    ] {
        let (status, answer) = setup
            .call(Method::POST, &project.surveys(), Some(body))
            .await;
        match attr {
            None => assert_eq!(status, StatusCode::CREATED, "{answer}"),
            Some(attr) => refused(status, &answer, Some(attr)),
        }
    }

    // 64 KiB of stored text: questions that land the survey on the bound, then one byte past it.
    let survey = setup
        .create(&project, json!({ "name": "big", "type": "api" }))
        .await;
    let max = oxtrail::surveys::MAX_SURVEY_BYTES;
    let size = |survey: &Value| {
        ["name", "description"]
            .iter()
            .map(|key| survey[*key].as_str().unwrap().len())
            .sum::<usize>()
            + survey["questions"].to_string().len()
            + survey["appearance"].to_string().len()
    };
    let room = max - size(&survey);
    let count = room.div_ceil(4_000);
    let questions = |delta: i64| -> Value {
        (0..count)
            .map(|at| {
                let mut length = (room / count) as i64;
                if at + 1 == count {
                    length += delta;
                }
                json!({ "type": "open", "question": "x".repeat(length as usize) })
            })
            .collect()
    };
    // A question's JSON costs more than its text: measure the first try, then move the last text by the difference.
    let (status, probe) = setup
        .patch(&project, &id(&survey), json!({ "questions": questions(0) }))
        .await;
    let measured = match status {
        StatusCode::OK => size(&probe),
        _ => probe["detail"]
            .as_str()
            .unwrap()
            .rsplit("this one is ")
            .next()
            .unwrap()
            .trim_end_matches('.')
            .parse()
            .unwrap(),
    };
    let over = measured as i64 - max as i64;
    let (status, at) = setup
        .patch(
            &project,
            &id(&survey),
            json!({ "questions": questions(-over) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{at}");
    assert_eq!(size(&at), max);
    let (status, past) = setup
        .patch(
            &project,
            &id(&survey),
            json!({ "questions": questions(1 - over) }),
        )
        .await;
    refused(status, &past, None);
    assert_eq!(
        past["detail"],
        format!(
            "A survey is at most {max} bytes of text and JSON; this one is {}.",
            max + 1
        )
    );

    // Paging bounds.
    for (path, ok) in [
        (format!("{}?limit=1000", project.surveys()), true),
        (format!("{}?limit=1001", project.surveys()), false),
        (
            format!("{}responses/?limit=500", project.survey(&id(&survey))),
            true,
        ),
        (
            format!("{}responses/?limit=501", project.survey(&id(&survey))),
            false,
        ),
        (
            format!("{}responses/?limit=0", project.survey(&id(&survey))),
            false,
        ),
    ] {
        let (status, body) = setup.call(Method::GET, &path, None).await;
        if ok {
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        } else {
            refused(status, &body, Some("limit"));
        }
    }
    for (offset, ok) in [(100_000, true), (100_001, false)] {
        let path = format!("{}responses/?offset={offset}", project.survey(&id(&survey)));
        let (status, body) = setup.call(Method::GET, &path, None).await;
        if ok {
            assert_eq!(status, StatusCode::OK, "{path}: {body}");
        } else {
            refused(status, &body, Some("offset"));
        }
    }
    let ids = |count: usize| {
        (0..count)
            .map(|_| uuid::Uuid::now_v7().to_string())
            .collect::<Vec<_>>()
            .join(",")
    };
    let (status, _) = setup
        .call(
            Method::GET,
            &format!(
                "{}responses_count/?survey_ids={}",
                project.surveys(),
                ids(1_000)
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, body) = setup
        .call(
            Method::GET,
            &format!(
                "{}responses_count/?survey_ids={}",
                project.surveys(),
                ids(1_001)
            ),
            None,
        )
        .await;
    refused(status, &body, Some("survey_ids"));
}

#[tokio::test]
async fn a_project_runs_fifty_surveys_and_keeps_a_thousand() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let mut created = Vec::new();
    for at in 0..oxtrail::surveys::MAX_SURVEYS {
        let survey = setup
            .create(&project, json!({ "name": format!("s{at}"), "type": "api" }))
            .await;
        created.push(id(&survey));
    }
    let (status, body) = setup
        .call(
            Method::POST,
            &project.surveys(),
            Some(json!({ "name": "one more", "type": "api" })),
        )
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("A project keeps at most 1000 surveys, archived ones included: delete one first.")
        )
    );
    let listed = |path: String| {
        let setup = &setup;
        async move {
            let page = setup.get(&path).await;
            let ids: Vec<String> = page["results"].as_array().unwrap().iter().map(id).collect();
            (page["count"].as_u64(), ids)
        }
    };
    let newest_first: Vec<String> = created.iter().rev().cloned().collect();
    assert_eq!(
        listed(format!("{}?limit=1000", project.surveys())).await,
        (Some(1_000), newest_first.clone())
    );
    assert_eq!(
        listed(format!("{}?limit=60&offset=30", project.surveys())).await,
        (Some(1_000), newest_first[30..90].to_vec()),
        "a page across two chunks of 50"
    );
    for survey in &created[..oxtrail::surveys::MAX_RUNNING] {
        let (status, body) = setup.action(&project, survey, "launch").await;
        assert_eq!(status, StatusCode::OK, "{body}");
    }
    let (status, body) = setup
        .action(&project, &created[oxtrail::surveys::MAX_RUNNING], "launch")
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("A project runs at most 50 surveys at once, and 50 are running: stop one first.")
        )
    );
    let (status, _) = setup
        .patch(
            &project,
            &created[oxtrail::surveys::MAX_RUNNING],
            json!({ "start_date": START }),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "PATCH start_date is held to the same bound"
    );
    assert_eq!(
        setup.public(&project.token).await["surveys"]
            .as_array()
            .unwrap()
            .len(),
        50
    );
}

#[tokio::test]
async fn results_read_at_most_a_hundred_thousand_responses() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    setup
        .patch(&project, &survey, json!({ "start_date": START }))
        .await;
    let survey_id = uuid::Uuid::parse_str(&survey).unwrap();
    let limit = oxtrail::surveys::MAX_RESULT_EVENTS;
    for from in (0..=limit).step_by(1_000) {
        let rows: Vec<String> = (from..(from + 1_000).min(limit + 1))
            .map(|at| {
                let uuid = uuid::Uuid::now_v7();
                format!(
                    "(X'{}', X'{}', X'{}', 'shown', {}, 'd{at}', '{uuid}')",
                    hex(project.id.as_bytes()),
                    hex(uuid.as_bytes()),
                    hex(survey_id.as_bytes()),
                    T0 + at as i64
                )
            })
            .collect();
        setup
            .sql(&format!(
                "INSERT INTO survey_events (project_id, uuid, survey_id, kind, timestamp_ms, distinct_id, submission) \
                 VALUES {}",
                rows.join(", ")
            ))
            .await;
    }
    let stats = setup
        .get(&format!("{}stats/", project.survey(&survey)))
        .await;
    assert_eq!(
        stats["stats"]["survey shown"]["total_count"], 100_001,
        "shown events are counted, not held"
    );
    setup.sql("UPDATE survey_events SET kind = 'sent'").await;
    let (status, body) = setup
        .call(
            Method::GET,
            &format!("{}stats/", project.survey(&survey)),
            None,
        )
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some(
                "This range holds more than 100000 survey responses; ask for a shorter one with date_from and date_to."
            )
        )
    );
    setup
        .sql("DELETE FROM survey_events WHERE rowid = (SELECT max(rowid) FROM survey_events)")
        .await;
    let stats = setup
        .get(&format!("{}stats/", project.survey(&survey)))
        .await;
    assert_eq!(stats["stats"]["survey sent"]["total_count"], 100_000);
}

/// A survey without an end, asked without `date_to`, counts an event a client's clock stamped ahead, as PostHog's.
#[tokio::test]
async fn stats_without_an_end_count_events_stamped_ahead() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    setup
        .patch(&project, &survey, json!({ "start_date": START }))
        .await;
    let survey_id = uuid::Uuid::parse_str(&survey).unwrap();
    let ahead = jiff::Timestamp::now().as_millisecond() + 3_600_000;
    let rows: Vec<String> = [T0 + 60_000, ahead]
        .iter()
        .map(|ms| {
            format!(
                "(X'{}', X'{}', X'{}', 'shown', {ms}, 'd', 's{ms}')",
                hex(project.id.as_bytes()),
                hex(uuid::Uuid::now_v7().as_bytes()),
                hex(survey_id.as_bytes()),
            )
        })
        .collect();
    setup
        .sql(&format!(
            "INSERT INTO survey_events (project_id, uuid, survey_id, kind, timestamp_ms, distinct_id, submission) \
             VALUES {}",
            rows.join(", ")
        ))
        .await;
    let stats = setup
        .get(&format!("{}stats/", project.survey(&survey)))
        .await;
    assert_eq!(stats["stats"]["survey shown"]["total_count"], 2);
}

#[tokio::test]
async fn results_hold_at_most_sixty_four_mebibytes() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    setup
        .patch(&project, &survey, json!({ "start_date": START }))
        .await;
    let survey_id = uuid::Uuid::parse_str(&survey).unwrap();
    // Each row costs 256 bytes plus its distinct id (5), submission (36) and answers: 16 KiB, 4,096 rows to the bound.
    let row = 16_384;
    let rows = oxtrail::surveys::MAX_RESULT_BYTES / row;
    let blank = json!({ "$survey_response": "" }).to_string().len();
    let answers = json!({ "$survey_response": "x".repeat(row - 256 - 5 - 36 - blank) }).to_string();
    for from in (0..rows).step_by(256) {
        let values: Vec<String> = (from..from + 256)
            .map(|at| {
                let uuid = uuid::Uuid::now_v7();
                format!(
                    "(X'{}', X'{}', X'{}', 'sent', {}, 'd{at:04}', '{uuid}', '{answers}')",
                    hex(project.id.as_bytes()),
                    hex(uuid.as_bytes()),
                    hex(survey_id.as_bytes()),
                    T0 + at as i64
                )
            })
            .collect();
        setup
            .sql(&format!(
                "INSERT INTO survey_events (project_id, uuid, survey_id, kind, timestamp_ms, distinct_id, submission, \
                 answers) VALUES {}",
                values.join(", ")
            ))
            .await;
    }
    let path = format!("{}responses/?limit=1", project.survey(&survey));
    assert_eq!(setup.get(&path).await["has_more"], true);
    setup
        .sql("UPDATE survey_events SET distinct_id = 'd00000' WHERE distinct_id = 'd0000'")
        .await;
    let (status, body) = setup.call(Method::GET, &path, None).await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some(
                "This range's survey responses hold more than 64 MiB, the most one request reads; ask for a shorter \
                 one with since and until."
            )
        )
    );
}

#[tokio::test]
async fn archived_responses_leave_the_results_that_ask() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = answered(&setup, &project).await;
    let rows = setup
        .get(&format!("{}responses/", project.survey(&survey)))
        .await["results"]
        .clone();
    let c = rows[0]["uuid"].as_str().unwrap().to_owned();
    let archive =
        |uuid: &str, action: &str| format!("{}responses/{uuid}/{action}/", project.survey(&survey));
    assert_eq!(
        setup
            .call(Method::POST, &archive(&c, "archive"), None)
            .await,
        (StatusCode::OK, json!(200))
    );
    assert_eq!(
        setup
            .get(&format!(
                "{}archived-response-uuids/",
                project.survey(&survey)
            ))
            .await,
        json!([c])
    );
    let kept = |query: &'static str| {
        let path = format!("{}responses/{query}", project.survey(&survey));
        let setup = &setup;
        async move { setup.get(&path).await["results"].as_array().unwrap().len() }
    };
    assert_eq!(
        (kept("").await, kept("?exclude_archived=true").await),
        (2, 1)
    );
    let sent = |query: &'static str| {
        let path = format!("{}stats/{query}", project.survey(&survey));
        let setup = &setup;
        async move { setup.get(&path).await["stats"]["survey sent"]["total_count"].clone() }
    };
    assert_eq!(
        (sent("").await, sent("?exclude_archived=true").await),
        (json!(2), json!(1))
    );
    let counted = |query: &'static str| {
        let path = format!("{}responses_count/{query}", project.surveys());
        let setup = &setup;
        async move { setup.get(&path).await }
    };
    assert_eq!(
        (counted("").await, counted("?exclude_archived=true").await),
        (json!({ survey.clone(): 2 }), json!({ survey.clone(): 1 }))
    );
    let (status, body) = setup
        .call(Method::POST, &archive("nope", "archive"), None)
        .await;
    assert_eq!(
        (status, body),
        (
            StatusCode::BAD_REQUEST,
            json!({ "detail": "Invalid UUID format" })
        )
    );
    let (status, _) = setup
        .call(
            Method::POST,
            &archive(&c, "archive").replace(&survey, &uuid::Uuid::now_v7().to_string()),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert_eq!(
        setup
            .call(Method::POST, &archive(&c, "unarchive"), None)
            .await,
        (StatusCode::OK, json!(200))
    );
    assert_eq!(kept("?exclude_archived=true").await, 2);

    // A survey keeps 100,000 archived responses: the last one fits, one more is refused, a repeat is no change.
    let survey_id = uuid::Uuid::parse_str(&survey).unwrap();
    let max = oxtrail::surveys::api::MAX_ARCHIVED;
    for from in (0..max - 1).step_by(1_000) {
        let values: Vec<String> = (from..(from + 1_000).min(max - 1))
            .map(|_| {
                format!(
                    "(X'{}', X'{}', X'{}', 0)",
                    hex(project.id.as_bytes()),
                    hex(survey_id.as_bytes()),
                    hex(uuid::Uuid::now_v7().as_bytes())
                )
            })
            .collect();
        setup
            .sql(&format!(
                "INSERT INTO survey_archived_responses (project_id, survey_id, response_uuid, archived_at_ms) VALUES {}",
                values.join(", ")
            ))
            .await;
    }
    assert_eq!(
        setup
            .call(Method::POST, &archive(&c, "archive"), None)
            .await,
        (StatusCode::OK, json!(200))
    );
    let other = rows[1]["uuid"].as_str().unwrap();
    let (status, body) = setup
        .call(Method::POST, &archive(other, "archive"), None)
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some("A survey keeps at most 100000 archived responses: unarchive one first.")
        )
    );
    assert_eq!(
        setup
            .call(Method::POST, &archive(&c, "archive"), None)
            .await,
        (StatusCode::OK, json!(200))
    );
}

#[tokio::test]
async fn question_labels_name_each_question_with_an_id() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let max = oxtrail::surveys::api::MAX_LABEL;
    let checkout = setup.create(&project, feedback("Checkout")).await;
    let long = setup
        .create(
            &project,
            json!({ "name": "Long", "type": "api", "questions": [
                { "type": "open", "question": "é".repeat(max / 2) },
                { "type": "open", "question": format!("{}é", "x".repeat(max - 1)) },
            ] }),
        )
        .await;
    let labels = setup
        .get(&format!("{}question_labels/", project.surveys()))
        .await;
    let ids = question_ids(&checkout);
    assert_eq!(
        labels["labels"][0],
        json!({ "question_id": ids[0], "question_text": "How was checkout?", "question_index": 0, "survey_id": id(&checkout), "survey_name": "Checkout" })
    );
    assert_eq!(labels["labels"][1]["question_index"], 1);
    assert_eq!(
        labels["labels"][2]["question_text"],
        "é".repeat(max / 2),
        "{max} bytes are kept whole"
    );
    assert_eq!(
        labels["labels"][3]["question_text"],
        format!("{}…", "x".repeat(max - 3)),
        "one byte more is cut, the cut marked"
    );
    assert_eq!(labels["labels"][3]["survey_id"], id(&long));
    assert_eq!(labels["labels"].as_array().unwrap().len(), 4);
}

#[tokio::test]
async fn running_surveys_are_served_in_at_most_a_mebibyte() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let max = oxtrail::surveys::MAX_RUNNING_BYTES;
    let served = |survey: &Value| {
        survey["name"].as_str().unwrap().len()
            + ["questions", "conditions", "appearance", "translations"]
                .iter()
                .filter(|key| !survey[**key].is_null())
                .map(|key| survey[*key].to_string().len())
                .sum::<usize>()
    };
    let questions = |texts: &[usize]| -> Value {
        texts
            .iter()
            .map(|length| json!({ "type": "open", "question": "x".repeat(*length) }))
            .collect()
    };
    let mut total = 0;
    for at in 0..17 {
        let survey = setup
            .create(
                &project,
                json!({ "name": format!("s{at:02}"), "type": "api", "questions": questions(&[5_000; 12]) }),
            )
            .await;
        let (status, launched) = setup.action(&project, &id(&survey), "launch").await;
        assert_eq!(status, StatusCode::OK, "{launched}");
        total += served(&launched);
    }
    let last = setup
        .create(
            &project,
            json!({ "name": "last", "type": "api", "questions": questions(&[1; 5]) }),
        )
        .await;
    // Each text grows by what is left, up to 5,000 characters, until the project's texts are exactly the bound.
    let mut left = max - total - served(&last);
    let lengths: Vec<usize> = (0..5)
        .map(|_| {
            let grown = left.min(4_999);
            left -= grown;
            1 + grown
        })
        .collect();
    assert_eq!(left, 0);
    let (status, last) = setup
        .patch(
            &project,
            &id(&last),
            json!({ "questions": questions(&lengths) }),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{last}");
    assert_eq!(total + served(&last), max);
    let (status, body) = setup.action(&project, &id(&last), "launch").await;
    assert_eq!(status, StatusCode::OK, "exactly {max} bytes run: {body}");
    let (status, body) = setup
        .patch(&project, &id(&last), json!({ "name": "last!" }))
        .await;
    assert_eq!(
        (status, body["detail"].as_str()),
        (
            StatusCode::BAD_REQUEST,
            Some(
                "A project's running surveys are served in at most 1048576 bytes of names, questions, conditions, \
                 appearance and translations; with this one they would take 1048577. Stop a survey or shorten this one."
            )
        )
    );
    let (status, _) = setup
        .patch(&project, &id(&last), json!({ "name": "lst" }))
        .await;
    assert_eq!(status, StatusCode::OK, "a running survey may shrink");
    let one = setup
        .create(
            &project,
            json!({ "name": "xy", "type": "api", "questions": [] }),
        )
        .await;
    let (status, _) = setup.action(&project, &id(&one), "launch").await;
    assert_eq!(
        status,
        StatusCode::BAD_REQUEST,
        "1 byte of room, {} asked",
        served(&one)
    );
    assert_eq!(
        setup.public(&project.token).await["surveys"]
            .as_array()
            .unwrap()
            .len(),
        18
    );
}

#[tokio::test]
async fn answers_in_flight_hold_their_bytes_until_sent() {
    let answer = json!({ "surveys": [] }).to_string().len();
    let setup = Setup::with(|state| {
        state.surveys = std::sync::Arc::new(oxtrail::surveys::Cache::with_answer_bytes(2 * answer));
    })
    .await;
    let project = setup.project("Shop").await;
    let fetch = || {
        let request = Request::get(format!("/api/surveys/?token={}", project.token))
            .body(Body::empty())
            .unwrap();
        setup.app.clone().oneshot(request)
    };
    let first = fetch().await.unwrap();
    let second = fetch().await.unwrap();
    assert_eq!(
        (first.status(), second.status()),
        (StatusCode::OK, StatusCode::OK)
    );
    let refused = fetch().await.unwrap();
    assert_eq!(
        (
            refused.status(),
            refused.headers()[header::RETRY_AFTER].to_str().unwrap()
        ),
        (StatusCode::SERVICE_UNAVAILABLE, "1"),
        "both answers are unsent"
    );
    let body = first.into_body().collect().await.unwrap().to_bytes();
    assert_eq!(&body[..], b"{\"surveys\":[]}");
    drop(body);
    assert_eq!(
        fetch().await.unwrap().status(),
        StatusCode::OK,
        "a sent answer gives its bytes back"
    );
}

#[tokio::test]
async fn a_list_page_stops_at_eight_mebibytes_and_next_continues() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let max = oxtrail::surveys::api::MAX_PAGE_BYTES;
    let questions: Vec<Value> = (0..12)
        .map(|at| json!({ "type": "open", "question": format!("{at:02}{}", "x".repeat(4_998)) }))
        .collect();
    let mut created = Vec::new();
    while created.len() < 150 {
        let body = json!({ "name": format!("s{:03}", created.len()), "type": "api", "description": "d".repeat(1_000), "questions": questions });
        created.push(id(&setup.create(&project, body).await));
    }
    let (status, headers, text) = setup
        .raw(
            Request::get(format!("{}?limit=1000", project.surveys()))
                .header(header::COOKIE, &setup.cookie)
                .body(Body::empty())
                .unwrap(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers[header::CONTENT_TYPE], "application/json");
    let first: Value = serde_json::from_str(&text).unwrap();
    let results = first["results"].as_array().unwrap();
    assert!(
        results.len() < created.len(),
        "{} of {}",
        results.len(),
        created.len()
    );
    assert!(first["results"].to_string().len() - 2 <= max);
    assert_eq!(first["count"], 150);
    let next = first["next"].as_str().unwrap();
    assert!(
        next.contains(&format!("offset={}", results.len())),
        "{next}"
    );
    let second = setup.get(next).await;
    assert_eq!(second["next"], Value::Null);
    let listed: Vec<&str> = results
        .iter()
        .chain(second["results"].as_array().unwrap())
        .map(|survey| survey["id"].as_str().unwrap())
        .collect();
    let newest_first: Vec<&str> = created.iter().rev().map(String::as_str).collect();
    assert_eq!(listed, newest_first);
}

#[tokio::test]
async fn a_responses_page_stops_at_eight_mebibytes() {
    let setup = Setup::new().await;
    let project = setup.project("Shop").await;
    let survey = id(&setup.create(&project, feedback("Checkout")).await);
    setup
        .patch(&project, &survey, json!({ "start_date": START }))
        .await;
    let survey_id = uuid::Uuid::parse_str(&survey).unwrap();
    let insert = |at: i64, length: usize| {
        let uuid = uuid::Uuid::now_v7();
        let answers = json!({ "$survey_response_1": "x".repeat(length) }).to_string();
        format!(
            "INSERT INTO survey_events (project_id, uuid, survey_id, kind, timestamp_ms, distinct_id, submission, answers) \
             VALUES (X'{}', X'{}', X'{}', 'sent', {}, 'd{at}', '{uuid}', '{answers}')",
            hex(project.id.as_bytes()),
            hex(uuid.as_bytes()),
            hex(survey_id.as_bytes()),
            T0 + at * 1_000
        )
    };
    let path = |query: &str| format!("{}responses/{query}", project.survey(&survey));
    setup.sql(&insert(0, 1_000)).await;
    let probe = setup.get(&path("")).await["results"][0].to_string().len();
    setup.sql("DELETE FROM survey_events").await;
    // Three rows of equal size and their two commas fill the page exactly.
    let max = oxtrail::surveys::api::MAX_PAGE_BYTES;
    let row = (max - 2) / 3;
    assert_eq!(3 * row + 2, max);
    for at in 1..=3 {
        setup.sql(&insert(at, 1_000 + row - probe)).await;
    }
    let page = setup.get(&path("")).await;
    assert_eq!(
        (page["results"].as_array().unwrap().len(), &page["has_more"]),
        (3, &json!(false))
    );
    assert_eq!(page["results"].to_string().len() - 2, max);
    setup
        .sql(&format!(
            "UPDATE survey_events SET answers = '{}' WHERE distinct_id = 'd2'",
            json!({ "$survey_response_1": "x".repeat(1_001 + row - probe) })
        ))
        .await;
    let page = setup.get(&path("")).await;
    assert_eq!(
        (page["results"].as_array().unwrap().len(), &page["has_more"]),
        (2, &json!(true)),
        "one byte past"
    );
    let next = page["next"].as_str().unwrap();
    assert!(next.contains("offset=2"), "{next}");
    assert_eq!(
        setup.get(next).await["results"].as_array().unwrap().len(),
        1
    );
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|byte| format!("{byte:02X}")).collect()
}

#[tokio::test]
async fn a_widget_without_a_type_gets_the_tab() {
    let setup = Setup::new().await;
    let project = setup.project("Widgets").await;
    let survey = setup
        .create(
            &project,
            json!({"name": "w", "type": "widget", "appearance": {"widgetColor": "black"}}),
        )
        .await;
    assert_eq!(survey["appearance"]["widgetType"], "tab");
    assert_eq!(survey["appearance"]["widgetLabel"], "Feedback");
    assert_eq!(survey["appearance"]["widgetColor"], "black");
    let (status, changed) = setup
        .patch(
            &project,
            &id(&survey),
            json!({"appearance": {"widgetType": null, "widgetLabel": "Ideas?"}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["appearance"]["widgetType"], "tab");
    assert_eq!(changed["appearance"]["widgetLabel"], "Ideas?");
    let (_, chosen) = setup
        .patch(
            &project,
            &id(&survey),
            json!({"appearance": {"widgetType": "button"}}),
        )
        .await;
    assert_eq!(chosen["appearance"]["widgetType"], "button");
    assert!(chosen["appearance"].get("widgetLabel").is_none());
    let popover = setup
        .create(
            &project,
            json!({"name": "p", "type": "popover", "appearance": {}}),
        )
        .await;
    assert!(popover["appearance"].get("widgetType").is_none());
}
