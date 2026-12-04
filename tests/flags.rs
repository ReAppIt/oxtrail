//! Feature flags: PostHog's flags API, its limits, `/flags` and `/decide` with real flags, remote config's
//! `hasFeatureFlags`, and projects kept apart.

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::client::Proxies;
use oxtrail::geoip::Geoip;
use oxtrail::http::{AppState, router};
use oxtrail::intake::budget::Budget;
use oxtrail::intake::writer::{EventWriter, NewEvent};
use oxtrail::persons;
use serde_json::{Value, json};
use tower::ServiceExt;

struct Setup {
    app: Router,
    db: toasty::Db,
    cookie: String,
    project: String,
    project_id: uuid::Uuid,
    token: String,
}

impl Setup {
    async fn new() -> Self {
        Self::with(|_| {}).await
    }

    async fn with(configure: impl FnOnce(&mut AppState)) -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 10);
        let mut state = AppState::new(db.clone(), events);
        configure(&mut state);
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
        let mut setup = Self {
            app,
            db,
            cookie: cookie.split(';').next().unwrap().to_owned(),
            project: String::new(),
            project_id: uuid::Uuid::nil(),
            token: String::new(),
        };
        setup.switch(setup.create_project("Shop").await);
        setup
    }

    async fn create_project(&self, name: &str) -> Value {
        let (status, project) = self
            .call(Method::POST, "/api/projects/", json!({ "name": name }))
            .await;
        assert_eq!(status, StatusCode::CREATED, "{project}");
        project
    }

    fn switch(&mut self, project: Value) {
        self.project = project["id"].to_string();
        self.project_id = uuid::Uuid::parse_str(project["uuid"].as_str().unwrap()).unwrap();
        self.token = project["api_token"].as_str().unwrap().to_owned();
    }

    async fn call(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let (status, bytes) = self.raw(method, path, body).await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    async fn raw(&self, method: Method, path: &str, body: Value) -> (StatusCode, Vec<u8>) {
        let request = Request::builder()
            .method(method)
            .uri(path)
            .header(header::COOKIE, &self.cookie)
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

    /// Sends a `/flags` or `/decide` request with this project's token and `body`'s fields.
    async fn flags(&self, path: &str, body: Value) -> (StatusCode, Value) {
        let mut body = body;
        if body.get("token").is_none() {
            body["token"] = json!(self.token);
        }
        let request = Request::post(path)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", "203.0.113.7")
            .body(Body::from(body.to_string()))
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let status = response.status();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        let answer = serde_json::from_slice(&bytes)
            .unwrap_or_else(|_| Value::String(String::from_utf8_lossy(&bytes).into_owned()));
        (status, answer)
    }

    /// Stores events through the writer, as intake does after parsing: `(event, distinct_id, properties)`.
    async fn ingest(&self, events: &[(&str, &str, Value)]) {
        let (writer, task) = EventWriter::start(self.db.clone(), 1_000);
        let batch = events
            .iter()
            .map(|(event, distinct_id, properties)| {
                let mut properties = properties.as_object().unwrap().clone();
                let person = persons::prepare(event, &mut properties);
                NewEvent {
                    uuid: uuid::Uuid::now_v7(),
                    project_id: self.project_id,
                    event: (*event).to_owned(),
                    distinct_id: (*distinct_id).to_owned(),
                    timestamp_ms: 1_767_225_600_000,
                    received_at_ms: 1_767_225_600_000,
                    properties: Value::Object(properties).to_string(),
                    ip: None,
                    person,
                    exception: None,
                }
            })
            .collect();
        writer.try_send_all(batch).unwrap();
        drop(writer);
        task.await.unwrap();
    }

    async fn config(&self) -> Value {
        let request = Request::get(format!("/array/{}/config", self.token))
            .body(Body::empty())
            .unwrap();
        let response = self.app.clone().oneshot(request).await.unwrap();
        let bytes = response.into_body().collect().await.unwrap().to_bytes();
        serde_json::from_slice(&bytes).unwrap()
    }

    async fn get(&self, path: &str) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/feature_flags/{path}", self.project);
        self.call(Method::GET, &path, Value::Null).await
    }

    async fn send(&self, method: Method, path: &str, body: Value) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/feature_flags/{path}", self.project);
        self.call(method, &path, body).await
    }

    async fn create(&self, flag: Value) -> Value {
        let (status, created) = self.send(Method::POST, "", flag).await;
        assert_eq!(status, StatusCode::CREATED, "{created}");
        created
    }

    async fn boolean(&self, key: &str) -> Value {
        self.create(json!({
            "key": key,
            "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]},
        }))
        .await
    }

    async fn keys(&self, query: &str) -> Vec<String> {
        let query = query
            .replace(' ', "%20")
            .replace('"', "%22")
            .replace('[', "%5B")
            .replace(']', "%5D");
        let (status, page) = self.get(&format!("?{query}")).await;
        assert_eq!(status, StatusCode::OK, "{page}");
        page["results"]
            .as_array()
            .unwrap()
            .iter()
            .map(|flag| flag["key"].as_str().unwrap().to_owned())
            .collect()
    }
}

fn refusal(answer: &Value) -> (&str, &str, &Value) {
    (
        answer["code"].as_str().unwrap_or_default(),
        answer["detail"].as_str().unwrap_or_default(),
        &answer["attr"],
    )
}

#[tokio::test]
async fn a_flag_is_created_read_listed_and_changed_in_posthogs_shape() {
    let setup = Setup::new().await;
    let created = setup
        .create(json!({
            "key": "new-checkout",
            "name": "The new checkout",
            "filters": {
                "groups": [{"properties": [{"key": "plan", "value": ["pro"], "operator": "exact", "type": "person"}],
                            "rollout_percentage": 50}],
                "multivariate": {"variants": [{"key": "control", "rollout_percentage": 50},
                                              {"key": "test", "rollout_percentage": 50}]},
                "payloads": {"test": {"color": "blue"}},
            },
            "tags": ["Checkout ", "checkout", "growth"],
        }))
        .await;
    assert_eq!(created["version"], 1);
    assert_eq!(created["active"], true);
    assert_eq!(created["status"], "ACTIVE");
    assert_eq!(created["tags"], json!(["checkout", "growth"]));
    assert_eq!(
        created["filters"]["payloads"]["test"],
        "{\"color\":\"blue\"}"
    );
    assert_eq!(created["is_eligible_for_experiment"], true);
    assert_eq!(created["created_by"]["email"], "ann@example.com");
    assert_eq!(created["evaluation_runtime"], "all");
    assert_eq!(created["bucketing_identifier"], "distinct_id");
    assert_eq!(created["experiment_set"], json!([]));
    let id = created["id"].as_i64().unwrap();

    let (status, read) = setup.get(&format!("{id}/")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read, created);
    let (_, page) = setup.get("").await;
    assert_eq!(page["count"], 1);
    assert_eq!(page["results"][0]["key"], "new-checkout");

    let (status, changed) = setup
        .send(
            Method::PATCH,
            &format!("{id}/"),
            json!({"name": "Checkout v2"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{changed}");
    assert_eq!(changed["version"], 2);
    assert_eq!(changed["name"], "Checkout v2");
    assert_eq!(changed["filters"], created["filters"]);

    let (status, body) = setup
        .raw(
            Method::DELETE,
            &format!("/api/projects/{}/feature_flags/{id}/", setup.project),
            Value::Null,
        )
        .await;
    assert_eq!(status, StatusCode::METHOD_NOT_ALLOWED);
    assert!(body.is_empty());
}

#[tokio::test]
async fn a_stale_version_conflicts_only_where_both_sides_changed_a_field() {
    let setup = Setup::new().await;
    let flag = setup.boolean("checkout").await;
    let id = flag["id"].as_i64().unwrap();
    setup
        .send(Method::PATCH, &format!("{id}/"), json!({"name": "Theirs"}))
        .await;

    let (status, answer) = setup
        .send(
            Method::PATCH,
            &format!("{id}/"),
            json!({"name": "Mine", "version": 1, "original_flag": flag}),
        )
        .await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert_eq!(answer["code"], "conflict");
    assert_eq!(
        answer["detail"],
        "The feature flag was updated by ann@example.com since you started editing it. Please refresh and try again."
    );

    let (status, answer) = setup
        .send(
            Method::PATCH,
            &format!("{id}/"),
            json!({"name": "", "active": false, "version": 1, "original_flag": flag}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    assert_eq!(
        answer["name"], "Theirs",
        "an unchanged stale field is not written back"
    );
    assert_eq!(answer["active"], false);
    assert_eq!(answer["version"], 3);

    let (status, _) = setup
        .send(
            Method::PATCH,
            &format!("{id}/"),
            json!({"name": "Plain", "version": 1}),
        )
        .await;
    assert_eq!(
        status,
        StatusCode::OK,
        "without original_flag a version never conflicts"
    );
}

#[tokio::test]
async fn writes_are_refused_as_posthog_refuses_them() {
    let setup = Setup::new().await;
    setup.boolean("taken").await;
    let refused = async |flag: Value| {
        let (status, answer) = setup.send(Method::POST, "", flag).await;
        assert_eq!(status, StatusCode::BAD_REQUEST, "{answer}");
        assert_eq!(answer["type"], "validation_error");
        answer
    };
    let groups = json!({"groups": [{"properties": [], "rollout_percentage": 100}]});

    let answer = refused(json!({"filters": groups})).await;
    assert_eq!(
        refusal(&answer),
        ("required", "This field is required.", &json!("key"))
    );
    let answer = refused(json!({"key": "has space", "filters": groups})).await;
    assert_eq!(answer["code"], "invalid_key");
    let answer = refused(json!({"key": "taken", "filters": groups})).await;
    assert_eq!(
        refusal(&answer),
        (
            "unique",
            "There is already a feature flag with this key.",
            &json!("key")
        )
    );
    let answer = refused(json!({"key": "x", "filters": {"groups": [{"properties": [
        {"key": "id", "type": "cohort", "value": 3}
    ]}]}}))
    .await;
    assert_eq!(answer["detail"], "Oxtrail doesn't support cohorts yet.");
    let answer = refused(
        json!({"key": "x", "filters": {"groups": [{"rollout_percentage": 100}],
        "holdout": {"id": 1, "exclusion_percentage": 10}}}),
    )
    .await;
    assert!(
        answer["detail"].as_str().unwrap().contains("holdouts"),
        "{answer}"
    );
    let answer =
        refused(json!({"key": "x", "filters": groups, "has_encrypted_payloads": true})).await;
    assert_eq!(answer["attr"], "has_encrypted_payloads");
    let answer = refused(
        json!({"key": "x", "filters": {"groups": [], "multivariate": {"variants": [
            {"key": "true", "rollout_percentage": 100}
        ]}}}),
    )
    .await;
    assert_eq!(answer["attr"], "filters");
    let answer = refused(
        json!({"key": "x", "filters": {"groups": [{"properties": [], "rollout_percentage": 100,
        "variant": "missing"}]}}),
    )
    .await;
    assert!(
        answer["code"].as_str().unwrap().starts_with("cross_field."),
        "{answer}"
    );
    let answer = refused(json!({"key": "x", "filters": {"version": 2, "groups": []}})).await;
    assert_eq!(answer["attr"], "filters");
    let answer =
        refused(json!({"key": "x", "filters": groups, "evaluation_runtime": "edge"})).await;
    assert_eq!(answer["code"], "invalid_choice");
    let answer = refused(
        json!({"key": "x", "filters": groups, "bucketing_identifier": "device_id",
        "ensure_experience_continuity": true}),
    )
    .await;
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("device ID bucketing")
    );
    let answer = refused(json!(["key"])).await;
    assert_eq!(
        answer["detail"],
        "Invalid data. Expected a dictionary, but got list."
    );
}

#[tokio::test]
async fn a_remote_config_flag_serves_everyone() {
    let setup = Setup::new().await;
    let flag = setup
        .create(json!({"key": "config", "is_remote_configuration": true, "filters": {"payloads": {"true": "1"}}}))
        .await;
    assert_eq!(
        flag["filters"]["groups"],
        json!([{"aggregation_group_type_index": null, "properties": [], "rollout_percentage": 100, "variant": null}])
    );
    let flag = setup
        .create(json!({"key": "config-2", "is_remote_configuration": true,
            "filters": {"groups": [{"properties": [], "rollout_percentage": 0}]}}))
        .await;
    assert_eq!(flag["filters"]["groups"][0]["rollout_percentage"], 100);
}

#[tokio::test]
async fn a_deleted_flag_is_kept_readable_and_out_of_the_list() {
    let setup = Setup::new().await;
    let id = setup.boolean("checkout").await["id"].as_i64().unwrap();
    let (status, deleted) = setup
        .send(Method::PATCH, &format!("{id}/"), json!({"deleted": true}))
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(deleted["status"], "DELETED");
    assert!(setup.keys("").await.is_empty());
    assert_eq!(setup.keys("deleted=true").await, ["checkout"]);
    let (status, read) = setup.get(&format!("{id}/")).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(read["deleted"], true);
    let (status, answer) = setup
        .send(Method::POST, &format!("{id}/enable/"), json!({}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer,
        json!({"success": false, "error": "This feature flag has been deleted. Restore it before enabling it."})
    );

    setup.boolean("checkout").await;
    let (status, restored) = setup
        .send(Method::PATCH, &format!("{id}/"), json!({"deleted": false}))
        .await;
    assert_eq!(status, StatusCode::OK, "{restored}");
    assert_eq!(restored["key"], "checkout-2");
}

#[tokio::test]
async fn enable_disable_archive_and_unarchive() {
    let setup = Setup::new().await;
    let id = setup.boolean("checkout").await["id"].as_i64().unwrap();
    let action = async |action: &str, body: Value| {
        setup
            .send(Method::POST, &format!("{id}/{action}/"), body)
            .await
    };

    let (status, answer) = action("disable", json!({"version": 7})).await;
    assert_eq!(status, StatusCode::CONFLICT);
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .starts_with("This feature flag has changed since version 7")
    );
    let (_, flag) = action("disable", json!({"version": 1})).await;
    assert_eq!(
        (flag["active"].clone(), flag["version"].clone()),
        (json!(false), json!(2))
    );
    let (_, flag) = action("disable", Value::Null).await;
    assert_eq!(
        flag["version"], 2,
        "disabling a disabled flag writes nothing"
    );

    let (_, flag) = action("enable", Value::Null).await;
    assert_eq!(flag["active"], true);
    let (_, flag) = action("archive", Value::Null).await;
    assert_eq!(
        (flag["archived"].clone(), flag["active"].clone()),
        (json!(true), json!(false))
    );
    assert_eq!(flag["status"], "ARCHIVED");
    assert!(setup.keys("").await.is_empty());
    assert_eq!(setup.keys("archived=true").await, ["checkout"]);
    let (status, answer) = action("enable", Value::Null).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "Cannot enable an archived feature flag. Unarchive it first."
    );
    let (_, flag) = action("unarchive", Value::Null).await;
    assert_eq!(
        (flag["archived"].clone(), flag["active"].clone()),
        (json!(false), json!(false))
    );
    assert_eq!(setup.keys("").await, ["checkout"]);
}

#[tokio::test]
async fn the_rollout_actions_change_conditions_and_variants() {
    let setup = Setup::new().await;
    let flag = setup
        .create(json!({"key": "checkout", "filters": {"groups": [
            {"properties": [{"key": "plan", "value": ["pro"], "operator": "exact", "type": "person"}],
             "rollout_percentage": 10}
        ]}}))
        .await;
    let id = flag["id"].as_i64().unwrap();
    let action = async |action: &str, body: Value| {
        setup
            .send(Method::POST, &format!("{id}/{action}/"), body)
            .await
    };

    let (status, answer) = action(
        "set_release_condition_rollout",
        json!({"condition_index": 0, "rollout_percentage": 40}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["attr"], "version");
    let (status, answer) = action(
        "set_release_condition_rollout",
        json!({"condition_index": 1, "rollout_percentage": 40, "version": 1}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "This feature flag has no release condition at index 1. It has 1, so the valid indexes are 0 through 0."
    );
    let (status, answer) = action(
        "set_release_condition_rollout",
        json!({"condition_index": 0, "rollout_percentage": 101, "version": 1}),
    )
    .await;
    assert_eq!(
        (status, answer["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("max_value"))
    );
    let (status, answer) = action(
        "set_release_condition_rollout",
        json!({"condition_index": 0, "rollout_percentage": 40, "version": 3}),
    )
    .await;
    assert_eq!(status, StatusCode::CONFLICT, "{answer}");
    let (_, flag) = action(
        "set_release_condition_rollout",
        json!({"condition_index": 0, "rollout_percentage": 40, "version": 1}),
    )
    .await;
    assert_eq!(flag["filters"]["groups"][0]["rollout_percentage"], 40);
    assert_eq!(flag["version"], 2);

    let (status, answer) = action(
        "roll_out_to_everyone",
        json!({"version": 2, "variant_key": "test"}),
    )
    .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "This feature flag has no variants, so it cannot roll one out. Omit `variant_key`."
    );
    let (_, flag) = action("roll_out_to_everyone", json!({"version": 2})).await;
    assert_eq!(
        flag["filters"]["groups"][0],
        json!({"aggregation_group_type_index": null, "properties": [], "rollout_percentage": 100})
    );
    assert_eq!(flag["filters"]["groups"].as_array().unwrap().len(), 2);
    let (_, again) = action("roll_out_to_everyone", json!({"version": 3})).await;
    assert_eq!(
        again["version"], 3,
        "a flag already rolled out to everyone is not written"
    );

    let multivariate = setup
        .create(json!({"key": "colors", "filters": {"groups": [{"properties": [], "rollout_percentage": 100}],
            "multivariate": {"variants": [{"key": "red", "rollout_percentage": 50},
                                          {"key": "blue", "rollout_percentage": 50}]}}}))
        .await;
    let id = multivariate["id"].as_i64().unwrap();
    let action = async |body: Value| {
        setup
            .send(Method::POST, &format!("{id}/roll_out_to_everyone/"), body)
            .await
    };
    let (_, answer) = action(json!({"version": 1})).await;
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("Pass one of: red, blue."),
        "{answer}"
    );
    let (_, answer) = action(json!({"version": 1, "variant_key": "green"})).await;
    assert_eq!(
        answer["detail"],
        "This feature flag has no variant 'green'. It defines: red, blue."
    );
    let (status, flag) = action(json!({"version": 1, "variant_key": "blue"})).await;
    assert_eq!(status, StatusCode::OK, "{flag}");
    assert_eq!(
        flag["filters"]["multivariate"]["variants"],
        json!([{"key": "red", "rollout_percentage": 0}, {"key": "blue", "rollout_percentage": 100}])
    );
    assert_eq!(flag["filters"]["groups"].as_array().unwrap().len(), 1);

    let enrollment = setup
        .create(json!({"key": "beta", "filters": {"groups": [{"rollout_percentage": 0}], "feature_enrollment": true}}))
        .await;
    let (status, answer) = setup
        .send(
            Method::POST,
            &format!("{}/roll_out_to_everyone/", enrollment["id"]),
            json!({"version": 1}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .contains("early access enrollment")
    );
}

#[tokio::test]
async fn dependent_flags_activity_and_dependency_guards() {
    let setup = Setup::new().await;
    let base = setup.boolean("base").await["id"].as_i64().unwrap();
    let dependent = setup
        .create(json!({"key": "dependent", "name": "", "filters": {"groups": [{"properties": [
            {"key": base.to_string(), "type": "flag", "operator": "flag_evaluates_to", "value": true}
        ], "rollout_percentage": 100}]}}))
        .await;
    let (_, dependents) = setup.get(&format!("{base}/dependent_flags/")).await;
    assert_eq!(
        dependents,
        json!([{"id": dependent["id"], "key": "dependent", "name": "dependent"}])
    );
    let (status, answer) = setup
        .send(Method::PATCH, &format!("{base}/"), json!({"deleted": true}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert!(
        answer["detail"]
            .as_str()
            .unwrap()
            .starts_with("Cannot delete this feature flag")
    );

    let empty = json!({"results": [], "next": null, "previous": null, "total_count": 0});
    assert_eq!(
        setup.get(&format!("{base}/activity/")).await,
        (StatusCode::OK, empty.clone())
    );
    assert_eq!(setup.get("activity/").await, (StatusCode::OK, empty));
    assert_eq!(setup.get("999/activity/").await.0, StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn the_list_filters_orders_and_pages_as_posthog_does() {
    let setup = Setup::new().await;
    for (key, name, tags) in [
        ("new-checkout", "Checkout", json!(["growth"])),
        ("dark_mode", "", json!(["ui"])),
        ("Pricing", "pricing page", json!([])),
    ] {
        setup
            .create(json!({"key": key, "name": name, "tags": tags,
                "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}}))
            .await;
    }
    setup
        .create(json!({"key": "colors", "active": false, "filters": {"groups": [{"rollout_percentage": 100}], "multivariate": {
            "variants": [{"key": "a", "rollout_percentage": 50}, {"key": "b", "rollout_percentage": 50}]}}}))
        .await;
    setup
        .create(
            json!({"key": "survey-targeting-1", "creation_context": "surveys",
            "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}}),
        )
        .await;

    assert_eq!(
        setup.keys("").await,
        ["colors", "Pricing", "dark_mode", "new-checkout"]
    );
    assert_eq!(setup.keys("search=new checkout").await, ["new-checkout"]);
    assert_eq!(setup.keys("search=darkmode").await, ["dark_mode"]);
    assert_eq!(setup.keys("search=PAGE").await, ["Pricing"]);
    assert_eq!(setup.keys("key=pricing").await, ["Pricing"]);
    assert_eq!(setup.keys("active=false").await, ["colors"]);
    assert_eq!(setup.keys("type=multivariant").await, ["colors"]);
    assert_eq!(
        setup.keys("type=boolean&order=key").await,
        ["Pricing", "dark_mode", "new-checkout"]
    );
    assert_eq!(
        setup.keys(r#"tags=["growth","ui"]&order=-key"#).await,
        ["new-checkout", "dark_mode"]
    );
    assert_eq!(
        setup.keys(r#"excluded_tags=["ui"]&type=boolean"#).await,
        ["Pricing", "new-checkout"]
    );
    assert_eq!(
        setup
            .keys(r#"excluded_properties=["colors","Pricing"]"#)
            .await,
        ["dark_mode", "new-checkout"]
    );
    let (_, page) = setup.get("?limit=2&offset=1").await;
    assert_eq!(page["count"], 4);
    assert_eq!(page["results"].as_array().unwrap().len(), 2);
    assert!(page["next"].as_str().unwrap().ends_with("limit=2&offset=3"));
    assert!(
        page["previous"]
            .as_str()
            .unwrap()
            .ends_with("limit=2&offset=0")
    );

    let (status, answer) = setup.get(&format!("?search={}", "a".repeat(201))).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["detail"], "Search term cannot exceed 200 characters");
    assert_eq!(
        setup
            .keys(&format!("search={}", "a".repeat(200)))
            .await
            .len(),
        0
    );
}

#[tokio::test]
async fn the_bulk_endpoints_answer_per_flag() {
    let setup = Setup::new().await;
    let base = setup.boolean("base").await["id"].as_i64().unwrap();
    let other = setup.boolean("other").await["id"].as_i64().unwrap();
    let dependent = setup
        .create(json!({"key": "dependent", "filters": {"groups": [{"properties": [
            {"key": base.to_string(), "type": "flag", "operator": "flag_evaluates_to", "value": true}
        ], "rollout_percentage": 100}]}}))
        .await["id"]
        .as_i64()
        .unwrap();

    let (_, keys) = setup
        .send(
            Method::POST,
            "bulk_keys/",
            json!({"ids": [base, other.to_string(), "x", null]}),
        )
        .await;
    assert_eq!(
        keys["keys"],
        json!({base.to_string(): "base", other.to_string(): "other"})
    );
    assert_eq!(keys["warning"], "Invalid flag IDs ignored: ['x', None]");
    let (status, answer) = setup
        .send(Method::POST, "bulk_keys/", json!({"ids": ["x"]}))
        .await;
    assert_eq!(
        (status, answer),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Invalid flag IDs provided"})
        )
    );
    assert_eq!(
        setup.send(Method::POST, "bulk_keys/", json!({})).await.1,
        json!({"keys": {}})
    );

    let (_, tagged) = setup
        .send(
            Method::POST,
            "bulk_update_tags/",
            json!({"ids": [base, other, 999], "action": "add", "tags": ["Beta", "ops"]}),
        )
        .await;
    assert_eq!(
        tagged,
        json!({"updated": [{"id": base, "tags": ["beta", "ops"]}, {"id": other, "tags": ["beta", "ops"]}],
               "skipped": [{"id": 999, "reason": "Not found or no edit access"}]})
    );
    let (_, tagged) = setup
        .send(
            Method::POST,
            "bulk_update_tags/",
            json!({"ids": [base], "action": "remove", "tags": ["ops"]}),
        )
        .await;
    assert_eq!(tagged["updated"], json!([{"id": base, "tags": ["beta"]}]));
    let (status, answer) = setup
        .send(
            Method::POST,
            "bulk_update_tags/",
            json!({"ids": [base], "action": "add", "tags": []}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(answer["detail"], "tags must not be empty for action 'add'.");

    let (status, answer) = setup
        .send(
            Method::POST,
            "bulk_delete/",
            json!({"ids": [base], "filters": {"search": "x"}}),
        )
        .await;
    assert_eq!(
        (status, answer),
        (
            StatusCode::BAD_REQUEST,
            json!({"error": "Provide either filters or ids, not both"})
        )
    );
    let (_, answer) = setup
        .send(
            Method::POST,
            "bulk_delete/",
            json!({"filters": {"name": "x"}}),
        )
        .await;
    assert_eq!(answer, json!({"error": "Unknown filter keys: name"}));
    let (status, deleted) = setup
        .send(
            Method::POST,
            "bulk_delete/",
            json!({"ids": [base, "nope", 999, other]}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{deleted}");
    assert_eq!(
        deleted["deleted"],
        json!([{"id": other, "key": "other", "rollout_state": "fully_rolled_out", "active_variant": null}])
    );
    assert_eq!(
        deleted["errors"],
        json!([
            {"id": "nope", "reason": "Invalid flag ID format"},
            {"id": 999, "reason": "Flag not found"},
            {"id": base, "key": "base",
             "reason": format!("Cannot delete because other flags depend on it: dependent (ID: {dependent})")},
        ])
    );
    let (_, deleted) = setup
        .send(
            Method::POST,
            "bulk_delete/",
            json!({"filters": {"search": "e"}}),
        )
        .await;
    let keys: Vec<&str> = deleted["deleted"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| flag["key"].as_str().unwrap())
        .collect();
    assert_eq!(
        keys,
        ["base", "dependent"],
        "a flag goes with the flags that depend on it"
    );
    assert!(setup.keys("").await.is_empty());
}

#[tokio::test]
async fn parts_of_the_api_not_served_yet_say_so() {
    let setup = Setup::new().await;
    let id = setup.boolean("new-checkout").await["id"].as_i64().unwrap();
    let detail = async |method: Method, path: &str| {
        let (status, answer) = setup.send(method, path, json!({})).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}: {answer}");
        answer["detail"].as_str().unwrap().to_owned()
    };
    assert_eq!(
        detail(Method::GET, "my_flags/").await,
        "Oxtrail doesn't serve feature flags my flags yet."
    );
    assert_eq!(
        detail(Method::GET, &format!("{id}/status/")).await,
        "Oxtrail doesn't serve feature flags status yet."
    );
    assert_eq!(
        detail(Method::GET, "new-checkout/remote_config/").await,
        "Oxtrail doesn't serve feature flags remote config yet."
    );
    assert_eq!(
        detail(Method::POST, "user_blast_radius/").await,
        "Oxtrail doesn't serve feature flags user blast radius yet."
    );
    assert_eq!(
        detail(Method::POST, &format!("{id}/versions/2/restore/")).await,
        "Oxtrail doesn't serve feature flags versions restore yet."
    );
}

#[tokio::test]
async fn flags_stay_in_their_project() {
    let mut setup = Setup::new().await;
    let shop = setup.project.clone();
    let id = setup.boolean("checkout").await["id"].as_i64().unwrap();
    setup.switch(setup.create_project("Blog").await);
    assert_eq!(setup.get(&format!("{id}/")).await.0, StatusCode::NOT_FOUND);
    assert_eq!(
        setup
            .send(Method::PATCH, &format!("{id}/"), json!({"name": "x"}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        setup
            .send(Method::POST, &format!("{id}/disable/"), json!({}))
            .await
            .0,
        StatusCode::NOT_FOUND
    );
    assert_eq!(
        setup
            .send(Method::POST, "bulk_keys/", json!({"ids": [id]}))
            .await
            .1,
        json!({"keys": {}})
    );
    let (_, deleted) = setup
        .send(Method::POST, "bulk_delete/", json!({"ids": [id]}))
        .await;
    assert_eq!(
        deleted["errors"],
        json!([{"id": id, "reason": "Flag not found"}])
    );
    let blog = setup.boolean("checkout").await;
    assert_ne!(blog["id"].as_i64().unwrap(), id);
    assert_eq!(setup.keys("").await, ["checkout"]);
    let (_, page) = setup
        .call(
            Method::GET,
            &format!("/api/projects/{shop}/feature_flags/"),
            Value::Null,
        )
        .await;
    assert_eq!(page["results"][0]["id"].as_i64().unwrap(), id);
    assert_eq!(page["results"][0]["active"], true);
}

/// Stores `count` small boolean flags of the project directly, as many rows at a time as fit a statement.
async fn insert_flags(setup: &Setup, count: usize, filters: &str) {
    for start in (0..count).step_by(200) {
        let rows = (start..count.min(start + 200))
            .map(|index| format!("(?1, 'filler-{index}', '', ?2, 1, 0, 0, 1, 0, 0, 'all', 'distinct_id', '[]', '[]', 0, 0)"))
            .collect::<Vec<_>>()
            .join(", ");
        toasty::sql::statement(format!(
            "INSERT INTO feature_flags (project_id, key, name, filters, active, deleted, archived, version, \
             ensure_experience_continuity, is_remote_configuration, evaluation_runtime, bucketing_identifier, tags, \
             evaluation_contexts, created_at_ms, updated_at_ms) VALUES {rows}"
        ))
        .bind(setup.project_id.as_bytes().to_vec())
        .bind(filters.to_owned())
        .exec(&mut setup.db.clone())
        .await
        .unwrap();
    }
}

#[tokio::test]
async fn a_project_holds_at_most_2000_flags() {
    let setup = Setup::new().await;
    insert_flags(&setup, 1_999, r#"{"groups":[]}"#).await;
    setup.boolean("two-thousandth").await;
    let (status, answer) = setup
        .send(
            Method::POST,
            "",
            json!({"key": "one-more", "filters": {"groups": [{"rollout_percentage": 1}]}}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "Maximum of 2,000 feature flags allowed per team. This project would have 2001. Please delete unused flags."
    );
}

#[tokio::test]
async fn a_projects_flags_hold_at_most_8_mib_of_filters() {
    let setup = Setup::new().await;
    let flag = setup.boolean("checkout").await;
    let id = flag["id"].as_i64().unwrap();
    let own = flag["filters"].to_string().len();
    let filler = |bytes: usize| format!(r#"{{"groups":[],"x":"{}"}}"#, "a".repeat(bytes - 20));
    insert_flags(&setup, 1, &filler(8 * 1024 * 1024 - own)).await;
    let (status, answer) = setup
        .send(
            Method::PATCH,
            &format!("{id}/"),
            json!({"name": "at the bound"}),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{answer}");
    toasty::sql::statement("UPDATE feature_flags SET filters = ?1 WHERE key = 'filler-0'")
        .bind(filler(8 * 1024 * 1024 - own + 1))
        .exec(&mut setup.db.clone())
        .await
        .unwrap();
    let (status, answer) = setup
        .send(
            Method::PATCH,
            &format!("{id}/"),
            json!({"name": "one past it"}),
        )
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "The project's flags would have 8388609 bytes of filters in all; a project can have at most 8388608."
    );
}

#[tokio::test]
async fn the_bulk_bounds_hold_at_their_value_and_refuse_one_past() {
    let setup = Setup::new().await;
    let ids = |count: usize| (1..=count).collect::<Vec<usize>>();
    let (status, _) = setup
        .send(Method::POST, "bulk_keys/", json!({"ids": ids(2_000)}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = setup
        .send(Method::POST, "bulk_keys/", json!({"ids": ids(2_001)}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "`ids` has 2001 items; one request can have at most 2000."
    );
    let (status, _) = setup
        .send(Method::POST, "bulk_delete/", json!({"ids": ids(2_000)}))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, _) = setup
        .send(Method::POST, "bulk_delete/", json!({"ids": ids(2_001)}))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    let tags = |count: usize| (0..count).map(|tag| format!("t{tag}")).collect::<Vec<_>>();
    let tag =
        |ids: Vec<usize>, tags: Vec<String>| json!({"ids": ids, "action": "set", "tags": tags});
    let (status, _) = setup
        .send(Method::POST, "bulk_update_tags/", tag(ids(500), tags(20)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = setup
        .send(Method::POST, "bulk_update_tags/", tag(ids(501), tags(1)))
        .await;
    assert_eq!(
        (status, answer["detail"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!("`ids` has 501 items; one request can have at most 500.")
        )
    );
    let (status, _) = setup
        .send(Method::POST, "bulk_update_tags/", tag(ids(100), tags(100)))
        .await;
    assert_eq!(status, StatusCode::OK);
    let (status, answer) = setup
        .send(Method::POST, "bulk_update_tags/", tag(ids(1), tags(101)))
        .await;
    assert_eq!(
        (status, answer["detail"].clone()),
        (
            StatusCode::BAD_REQUEST,
            json!("`tags` has 101 items; one request can have at most 100.")
        )
    );
    let (status, answer) = setup
        .send(Method::POST, "bulk_update_tags/", tag(ids(101), tags(100)))
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    assert_eq!(
        answer["detail"],
        "Too many changes in one request: ids × distinct tags must not exceed 10000."
    );
}

/// PostHog's consistency flags (`simple-flag` 45%, `multivariate-flag` 55% over five variants) with payloads, and a
/// disabled flag.
async fn consistency_flags(setup: &Setup) {
    setup
        .create(json!({"key": "simple-flag", "filters": {
            "groups": [{"properties": [], "rollout_percentage": 45}],
            "payloads": {"true": {"limit": 5}}}}))
        .await;
    setup
        .create(json!({"key": "multivariate-flag", "filters": {
            "groups": [{"properties": [], "rollout_percentage": 55}],
            "multivariate": {"variants": [
                {"key": "first-variant", "rollout_percentage": 50},
                {"key": "second-variant", "rollout_percentage": 20},
                {"key": "third-variant", "rollout_percentage": 20},
                {"key": "fourth-variant", "rollout_percentage": 5},
                {"key": "fifth-variant", "rollout_percentage": 5}]},
            "payloads": {"second-variant": "\"blue\"", "first-variant": 42}}}))
        .await;
    setup
        .create(json!({"key": "off", "active": false,
            "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}}))
        .await;
}

#[tokio::test]
async fn flags_answers_every_shape_with_the_projects_flags() {
    let setup = Setup::new().await;
    consistency_flags(&setup).await;
    let ids: std::collections::HashMap<String, i64> = setup.get("").await.1["results"]
        .as_array()
        .unwrap()
        .iter()
        .map(|flag| {
            (
                flag["key"].as_str().unwrap().to_owned(),
                flag["id"].as_i64().unwrap(),
            )
        })
        .collect();

    let (status, body) = setup
        .flags("/flags/?v=2", json!({"distinct_id": "distinct_id_1"}))
        .await;
    assert_eq!(status, StatusCode::OK, "{body}");
    assert_eq!(body["errorsWhileComputingFlags"], false);
    assert!(uuid::Uuid::parse_str(body["requestId"].as_str().unwrap()).is_ok());
    assert!(body["evaluatedAt"].as_i64().unwrap() > 0);
    assert!(body.get("hasFeatureFlags").is_none());
    assert_eq!(
        body["flags"]["simple-flag"],
        json!({"key": "simple-flag", "enabled": true, "variant": null,
               "reason": {"code": "condition_match", "condition_index": 0, "description": "Matched condition set 1"},
               "metadata": {"id": ids["simple-flag"], "version": 1, "description": null,
                            "payload": "{\"limit\":5}", "has_experiment": false}})
    );
    assert_eq!(
        body["flags"]["multivariate-flag"]["variant"],
        "second-variant"
    );
    assert_eq!(
        body["flags"]["multivariate-flag"]["metadata"]["payload"],
        "\"blue\""
    );
    assert!(
        body["flags"].get("off").is_none(),
        "a disabled flag is left out"
    );

    let (_, body) = setup
        .flags("/flags/?v=4", json!({"distinct_id": "distinct_id_3"}))
        .await;
    assert_eq!(
        body["flags"]["simple-flag"]["reason"],
        json!({"code": "out_of_rollout_bound", "condition_index": 0, "description": "Out of rollout bound"})
    );
    assert_eq!(
        body["flags"]["simple-flag"]["metadata"]["payload"],
        Value::Null
    );
    assert_eq!(body["flags"]["multivariate-flag"]["enabled"], false);

    let (_, body) = setup
        .flags("/flags/?v=1", json!({"distinct_id": "distinct_id_2"}))
        .await;
    assert_eq!(
        body["featureFlags"],
        json!({"simple-flag": true, "multivariate-flag": "first-variant"})
    );
    assert_eq!(
        body["featureFlagPayloads"],
        json!({"simple-flag": "{\"limit\":5}", "multivariate-flag": "42"})
    );
    assert!(body.get("flags").is_none());

    let (_, body) = setup
        .flags(
            "/flags/?config=true",
            json!({"distinct_id": "distinct_id_1"}),
        )
        .await;
    assert_eq!(
        body["featureFlags"],
        json!({"simple-flag": true, "multivariate-flag": "second-variant"})
    );
    assert_eq!(body["hasFeatureFlags"], true);

    let (_, body) = setup
        .flags("/decide/", json!({"distinct_id": "distinct_id_0"}))
        .await;
    assert_eq!(body["featureFlags"], json!(["multivariate-flag"]));
    assert_eq!(body["hasFeatureFlags"], true);
    let (_, body) = setup
        .flags("/decide/?v=2", json!({"distinct_id": "distinct_id_1"}))
        .await;
    assert_eq!(
        body["featureFlags"],
        json!({"simple-flag": true, "multivariate-flag": "second-variant"})
    );
    let (_, body) = setup
        .flags("/decide/?v=3", json!({"distinct_id": "distinct_id_3"}))
        .await;
    assert_eq!(
        body["featureFlags"],
        json!({"simple-flag": false, "multivariate-flag": false})
    );
    let (_, body) = setup
        .flags("/decide/?v=4", json!({"distinct_id": "distinct_id_0"}))
        .await;
    assert_eq!(
        body["flags"]["multivariate-flag"]["variant"],
        "second-variant"
    );

    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": 1, "flag_keys": ["simple-flag"]}),
        )
        .await;
    assert_eq!(body["flags"].as_object().unwrap().len(), 1, "{body}");
    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "distinct_id_1", "disable_flags": true}),
        )
        .await;
    assert_eq!(body["flags"], json!({}));
}

#[tokio::test]
async fn has_feature_flags_follows_the_projects_active_flags() {
    let mut setup = Setup::new().await;
    assert_eq!(setup.config().await["hasFeatureFlags"], false);
    let (_, body) = setup
        .flags("/flags/?v=2&config=true", json!({"distinct_id": "ann"}))
        .await;
    assert_eq!(body["hasFeatureFlags"], false);

    let id = setup.boolean("checkout").await["id"].as_i64().unwrap();
    assert_eq!(setup.config().await["hasFeatureFlags"], true);
    let (_, body) = setup
        .flags("/flags/?v=2&config=true", json!({"distinct_id": "ann"}))
        .await;
    assert_eq!(body["hasFeatureFlags"], true);
    let (_, body) = setup.flags("/decide/", json!({"distinct_id": "ann"})).await;
    assert_eq!(body["hasFeatureFlags"], true);

    setup
        .send(Method::POST, &format!("{id}/disable/"), Value::Null)
        .await;
    assert_eq!(setup.config().await["hasFeatureFlags"], false);
    setup
        .send(Method::POST, &format!("{id}/enable/"), Value::Null)
        .await;
    setup
        .send(Method::PATCH, &format!("{id}/"), json!({"deleted": true}))
        .await;
    assert_eq!(setup.config().await["hasFeatureFlags"], false);

    setup.switch(setup.create_project("Surveys only").await);
    setup
        .create(
            json!({"key": "survey-targeting-abc", "creation_context": "surveys",
            "filters": {"groups": [{"properties": [], "rollout_percentage": 100}]}}),
        )
        .await;
    assert!(
        setup.keys("").await.is_empty(),
        "a survey's flag is not listed"
    );
    assert_eq!(
        setup.config().await["hasFeatureFlags"],
        true,
        "a survey's flag counts"
    );
    let (_, body) = setup
        .flags("/flags/?v=2", json!({"distinct_id": "ann"}))
        .await;
    assert_eq!(
        body["flags"]["survey-targeting-abc"]["enabled"], true,
        "and is evaluated"
    );
}

#[tokio::test]
async fn known_absent_lists_of_a_wrong_shape_answer_posthogs_400() {
    let setup = Setup::new().await;
    setup.boolean("checkout").await;
    let keys = |count: usize| (0..count).map(|key| format!("k{key}")).collect::<Vec<_>>();
    for (field, value, message) in [
        (
            "person_property_keys_known_absent",
            json!("plan"),
            "person_property_keys_known_absent must be an array of strings",
        ),
        (
            "person_property_keys_known_absent",
            json!([1]),
            "person_property_keys_known_absent must be an array of strings",
        ),
        (
            "person_property_keys_known_absent",
            json!(keys(1_001)),
            "person_property_keys_known_absent allows at most 1000 keys",
        ),
        (
            "group_property_keys_known_absent",
            json!(["plan"]),
            "group_property_keys_known_absent must be an object whose values are arrays of strings",
        ),
        (
            "group_property_keys_known_absent",
            json!({"company": keys(1_001)}),
            "group_property_keys_known_absent allows at most 1000 keys per group type",
        ),
    ] {
        let (status, body) = setup
            .flags("/flags/?v=2", json!({"distinct_id": "ann", field: value}))
            .await;
        assert_eq!(
            (status, body),
            (StatusCode::BAD_REQUEST, json!(message)),
            "{field}"
        );
    }
    let (status, _) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "ann", "person_property_keys_known_absent": keys(1_000),
                   "group_property_keys_known_absent": {"company": keys(1_000)}}),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn stored_persons_and_groups_and_request_overrides_decide_flags() {
    let setup = Setup::new().await;
    setup
        .ingest(&[
            ("$pageview", "ann", json!({"$set": {"plan": "pro"}})),
            (
                "$groupidentify",
                "ann",
                json!({"$group_type": "company", "$group_key": "acme",
                "$group_set": {"tier": "enterprise"}}),
            ),
        ])
        .await;
    setup
        .create(json!({"key": "pro", "filters": {"groups": [{"properties": [
            {"key": "plan", "value": ["pro"], "operator": "exact", "type": "person"}], "rollout_percentage": 100}]}}))
        .await;
    setup
        .create(json!({"key": "enterprise", "filters": {"aggregation_group_type_index": 0, "groups": [{"properties": [
            {"key": "tier", "value": "enterprise", "operator": "exact", "type": "group", "group_type_index": 0}],
            "rollout_percentage": 100}]}}))
        .await;
    let enabled = |body: &Value, key: &str| body["flags"][key]["enabled"].clone();

    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "ann", "groups": {"company": "acme"}}),
        )
        .await;
    assert_eq!(
        (enabled(&body, "pro"), enabled(&body, "enterprise")),
        (json!(true), json!(true)),
        "{body}"
    );
    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "ann", "person_properties": {"plan": "free"},
            "groups": {"company": "acme"}, "group_properties": {"company": {"tier": "free"}}}),
        )
        .await;
    assert_eq!(
        (enabled(&body, "pro"), enabled(&body, "enterprise")),
        (json!(false), json!(false)),
        "overrides win"
    );
    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "ann", "groups": {"company": "acme"},
            "person_property_keys_known_absent": ["plan"],
            "group_property_keys_known_absent": {"company": ["tier"]}}),
        )
        .await;
    assert_eq!(
        (enabled(&body, "pro"), enabled(&body, "enterprise")),
        (json!(false), json!(false)),
        "known absent"
    );
    let (_, body) = setup
        .flags("/flags/?v=2", json!({"distinct_id": "ann"}))
        .await;
    assert_eq!(
        body["flags"]["enterprise"]["reason"]["code"],
        "no_group_type"
    );
    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "bob", "groups": {"company": "acme"}}),
        )
        .await;
    assert_eq!(
        (enabled(&body, "pro"), enabled(&body, "enterprise")),
        (json!(false), json!(true))
    );
}

#[tokio::test]
async fn geoip_fills_the_flag_properties_the_request_lacks() {
    let setup = Setup::with(|state| {
        state.geoip = Geoip::open(std::path::PathBuf::from("tests/fixtures/geoip.mmdb"));
        state.proxies = Proxies::Count(1);
    })
    .await;
    setup
        .create(json!({"key": "us", "filters": {"groups": [{"properties": [
            {"key": "$geoip_country_code", "value": ["US"], "operator": "exact", "type": "person"}],
            "rollout_percentage": 100}]}}))
        .await;
    let enabled = async |body: Value| {
        setup.flags("/flags/?v=2", body).await.1["flags"]["us"]["enabled"].clone()
    };
    assert_eq!(
        enabled(json!({"distinct_id": "ann"})).await,
        true,
        "203.0.113.7 is in Milton, US"
    );
    assert_eq!(
        enabled(json!({"distinct_id": "ann", "geoip_disable": true})).await,
        false
    );
    assert_eq!(
        enabled(json!({"distinct_id": "ann", "person_properties": {"$geoip_country_code": "SE"}}))
            .await,
        false,
        "the request's own value wins"
    );
    assert_eq!(
        enabled(json!({"distinct_id": "ann", "person_properties": {"$geoip_country_code": null}}))
            .await,
        true,
        "a null is filled"
    );
}

#[tokio::test]
async fn flags_answer_only_for_the_tokens_project() {
    let mut setup = Setup::new().await;
    setup.boolean("shop-only").await;
    let shop_token = setup.token.clone();
    setup.switch(setup.create_project("Blog").await);
    setup.boolean("blog-only").await;
    let (_, body) = setup
        .flags("/flags/?v=2", json!({"distinct_id": "ann"}))
        .await;
    assert_eq!(
        body["flags"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["blog-only"]
    );
    let (_, body) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "ann", "token": shop_token}),
        )
        .await;
    assert_eq!(
        body["flags"]
            .as_object()
            .unwrap()
            .keys()
            .collect::<Vec<_>>(),
        ["shop-only"]
    );
    let (status, _) = setup
        .flags(
            "/flags/?v=2",
            json!({"distinct_id": "ann", "token": "phc_nope"}),
        )
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let current = |token: &str| format!("/api/projects/@current/feature_flags/?token={token}");
    let (_, page) = setup
        .call(Method::GET, &current(&shop_token), Value::Null)
        .await;
    assert_eq!(page["results"][0]["key"], "shop-only");
    let (_, page) = setup
        .call(Method::GET, &current(&setup.token), Value::Null)
        .await;
    assert_eq!(page["results"][0]["key"], "blog-only");
    let (status, _) = setup
        .call(Method::GET, &current("phc_nope"), Value::Null)
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (_, page) = setup
        .call(
            Method::GET,
            "/api/projects/@current/feature_flags/",
            Value::Null,
        )
        .await;
    assert_eq!(
        page["results"][0]["key"], "shop-only",
        "without a token, the first project"
    );
}

#[tokio::test]
async fn flag_definitions_answer_a_json_404() {
    let setup = Setup::new().await;
    for path in [
        "/flags/definitions",
        "/flags/definitions/?token=phc_x&send_cohorts",
    ] {
        let (status, body) = setup.call(Method::GET, path, Value::Null).await;
        assert_eq!(status, StatusCode::NOT_FOUND, "{path}");
        assert_eq!(
            body["detail"],
            "Oxtrail doesn't serve feature flag local evaluation yet."
        );
    }
}

#[tokio::test]
async fn a_flags_body_is_bounded_before_it_is_read_and_decoded_inside_the_budget() {
    let setup = Setup::with(|state| state.in_flight = Budget::new(64 * 1024)).await;
    let declared = Request::post("/flags/?v=2")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::CONTENT_LENGTH, 2 * 1024 * 1024 + 1)
        .body(Body::empty())
        .unwrap();
    let response = setup.app.clone().oneshot(declared).await.unwrap();
    assert_eq!(response.status(), StatusCode::PAYLOAD_TOO_LARGE);

    let small = json!({"distinct_id": "ann", "person_properties": {"bio": "a".repeat(10_000)}});
    assert_eq!(setup.flags("/flags/?v=2", small).await.0, StatusCode::OK);
    let large = json!({"distinct_id": "ann", "person_properties": {"bio": "a".repeat(40_000)}});
    assert_eq!(
        setup.flags("/flags/?v=2", large).await.0,
        StatusCode::SERVICE_UNAVAILABLE,
        "the body and its decoded text are more than the budget holds"
    );
}
