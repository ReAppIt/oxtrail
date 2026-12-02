//! Symbol sets and releases as PostHog's CLI calls them, and JavaScript frames resolved against them.

use std::time::Duration;

use axum::Router;
use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::errors::symbols::Symbols;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::Event;
use posthog_symbol_data::{SourceAndMap, write_symbol_data};
use serde_json::{Value, json};
use sha2::{Digest, Sha512};
use tower::ServiceExt;

/// PostHog's CLI test case (`cli/tests/_cases/inject`, MIT): a chunk and its map after `sourcemap inject`.
const CHUNK: &str = "!function(){try{var e=\"undefined\"!=typeof window?window:\"undefined\"!=typeof global?global:\"undefined\"!=typeof globalThis?globalThis:\"undefined\"!=typeof self?self:{},n=(new e.Error).stack;n&&(e._posthogChunkIds=e._posthogChunkIds||{},e._posthogChunkIds[n]=\"00000-00000-00000\")}catch(e){}}();import{j as r,R as o}from\"./index-D_JuKIur.js\";function e(){const t=new Error(\"Exception created\");throw o.captureException(t),t}function c(){return r.jsx(\"button\",{onClick:()=>e(),children:\"Create exception\"})}export{c as default};\n//# sourceMappingURL=chunk.js.map\n\n//# chunkId=00000-00000-00000";
const MAP: &str = r#"{"chunk_id":"00000-00000-00000","file":"error-button-BPm7RXMz.js","mappings":"iVAEA,SAASA,GAAiB,CAChB,MAAAC,EAAQ,IAAI,MAAM,mBAAmB,EAC3CC,MAAAA,EAAQ,iBAAiBD,CAAK,EACxBA,CACV,CAEA,SAAwBE,GAAc,CAClC,aAAQ,SAAO,CAAA,QAAS,IAAMH,IAAkB,SAAgB,mBAAA,CACpE","names":["throwException","error","posthog","ErrorButton"],"sources":["../../src/error-button.tsx"],"sourcesContent":["import { posthog } from 'posthog-js'\n\nfunction throwException() {\n    const error = new Error('Exception created')\n    posthog.captureException(error)\n    throw error\n}\n\nexport default function ErrorButton() {\n    return <button onClick={() => throwException()}>Create exception</button>\n}\n"],"version":3}"#;

fn container(chunk: &str) -> Vec<u8> {
    write_symbol_data(SourceAndMap {
        minified_source: chunk.to_owned(),
        sourcemap: MAP.to_owned(),
    })
    .unwrap()
}

fn sha512(parts: &[&str]) -> String {
    let mut hasher = Sha512::new();
    for part in parts {
        hasher.update(part.as_bytes());
    }
    hasher
        .finalize()
        .iter()
        .map(|byte| format!("{byte:02x}"))
        .collect()
}

struct Setup {
    app: Router,
    db: toasty::Db,
    dir: std::path::PathBuf,
    cookie: String,
    key: String,
    token: String,
    number: i64,
}

impl Setup {
    async fn new(max_total_bytes: u64) -> Self {
        let db = oxtrail::db::open("turso::memory:").await.unwrap();
        let (events, _writer) = EventWriter::start(db.clone(), 1_000);
        let dir =
            std::env::temp_dir().join(format!("oxtrail-symbols-test-{}", uuid::Uuid::now_v7()));
        let mut state = AppState::new(db.clone(), events);
        state.symbols = Symbols::new(db.clone(), dir.clone(), max_total_bytes);
        let app = router(state);
        let mut setup = Self {
            app,
            db,
            dir,
            cookie: String::new(),
            key: String::new(),
            token: String::new(),
            number: 0,
        };
        let response = setup
            .send(
                Method::POST,
                "/api/signup",
                &[],
                Some(json!({ "name": "Ann", "email": "ann@example.com", "password": "correct horse battery" })),
            )
            .await;
        setup.cookie = response.0[header::SET_COOKIE.as_str()]
            .as_str()
            .unwrap()
            .split(';')
            .next()
            .unwrap()
            .to_owned();
        let (_, project) = setup
            .dashboard(
                Method::POST,
                "/api/projects/",
                Some(json!({ "name": "Shop" })),
            )
            .await;
        setup.number = project["id"].as_i64().unwrap();
        setup.token = project["api_token"].as_str().unwrap().to_owned();
        let (_, key) = setup
            .dashboard(
                Method::POST,
                "/api/personal_api_keys/",
                Some(json!({ "label": "cli" })),
            )
            .await;
        setup.key = key["value"].as_str().unwrap().to_owned();
        setup
    }

    /// One request; returns its headers (as JSON strings), status and body.
    async fn send(
        &self,
        method: Method,
        path: &str,
        headers: &[(&str, &str)],
        json: Option<Value>,
    ) -> (Value, StatusCode, Vec<u8>) {
        let mut request = Request::builder().method(method).uri(path);
        for (name, value) in headers {
            request = request.header(*name, *value);
        }
        let request = match json {
            Some(json) => request
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(json.to_string())),
            None => request.body(Body::empty()),
        }
        .unwrap();
        self.raw(request).await
    }

    async fn raw(&self, request: Request<Body>) -> (Value, StatusCode, Vec<u8>) {
        let response = self.app.clone().oneshot(request).await.unwrap();
        let headers: serde_json::Map<String, Value> = response
            .headers()
            .iter()
            .map(|(name, value)| (name.to_string(), json!(value.to_str().unwrap_or_default())))
            .collect();
        let status = response.status();
        let body = response
            .into_body()
            .collect()
            .await
            .unwrap()
            .to_bytes()
            .to_vec();
        (Value::Object(headers), status, body)
    }

    async fn dashboard(
        &self,
        method: Method,
        path: &str,
        body: Option<Value>,
    ) -> (StatusCode, Value) {
        let (_, status, bytes) = self
            .send(method, path, &[("cookie", &self.cookie)], body)
            .await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// As PostHog's CLI calls the API: the bearer key, the number, no trailing slash.
    async fn cli(&self, method: Method, path: &str, body: Option<Value>) -> (StatusCode, Value) {
        let path = format!("/api/projects/{}/{path}", self.number);
        let bearer = format!("Bearer {}", self.key);
        let (_, status, bytes) = self
            .send(
                method,
                &path,
                &[("authorization", &bearer), ("host", "127.0.0.1:8000")],
                body,
            )
            .await;
        (
            status,
            serde_json::from_slice(&bytes).unwrap_or(Value::Null),
        )
    }

    /// Check, start, PUT and finish, as `sourcemap upload` does; returns the set's id.
    async fn upload(&self, chunk_id: &str, bytes: &[u8], hash: &str, force: bool) -> String {
        let entry = json!([{ "chunk_id": chunk_id, "release_id": null, "content_hash": hash, "content_length": bytes.len() }]);
        let (status, checked) = self
            .cli(
                Method::POST,
                "error_tracking/symbol_sets/bulk_check_upload",
                Some(json!({ "symbol_sets": entry, "force": force, "skip_on_conflict": false })),
            )
            .await;
        assert_eq!(status, StatusCode::OK, "{checked}");
        assert_eq!(checked["chunk_ids_to_upload"], json!([chunk_id]));
        let (status, started) = self
            .cli(
                Method::POST,
                "error_tracking/symbol_sets/bulk_start_upload",
                Some(json!({ "symbol_sets": entry, "force": force, "skip_on_conflict": false,
                    "upload_attempt_id": uuid::Uuid::now_v7(), "upload_run_id": uuid::Uuid::now_v7() })),
            )
            .await;
        assert_eq!(status, StatusCode::CREATED, "{started}");
        let target = &started["id_map"][chunk_id];
        let put = target["presigned_put_url"].as_str().unwrap();
        assert_eq!(target["presigned_url"]["url"].as_str().unwrap(), put);
        assert!(put.starts_with(&format!(
            "http://127.0.0.1:8000/api/projects/{}/",
            self.number
        )));
        let (_, status, _) = self.raw(put_request(put, bytes.to_vec())).await;
        assert_eq!(status, StatusCode::NO_CONTENT);
        let id = target["symbol_set_id"].as_str().unwrap().to_owned();
        let (status, finished) = self
            .cli(
                Method::POST,
                "error_tracking/symbol_sets/bulk_finish_upload",
                Some(json!({ "content_hashes": { &id: hash }, "upload_attempt_id": uuid::Uuid::now_v7(),
                    "upload_run_id": uuid::Uuid::now_v7() })),
            )
            .await;
        assert_eq!(
            (status, finished),
            (StatusCode::CREATED, json!({ "success": true }))
        );
        id
    }

    /// Sends one `$exception` with posthog-js's frame shape; returns its stored properties.
    async fn capture(&self, frames: Value, extra: Value) -> Value {
        let mut properties = json!({ "$lib": "web", "$exception_list": [{
            "type": "Error", "value": "Exception created",
            "mechanism": { "type": "generic", "handled": true },
            "stacktrace": { "type": "raw", "frames": frames },
        }] });
        properties
            .as_object_mut()
            .unwrap()
            .extend(extra.as_object().unwrap().clone());
        let uuid = uuid::Uuid::now_v7();
        let body = json!({ "api_key": self.token, "batch": [{
            "event": "$exception", "distinct_id": "ann", "uuid": uuid, "properties": properties,
        }] });
        let (_, status, _) = self.send(Method::POST, "/batch/", &[], Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        self.stored(uuid).await
    }

    async fn stored(&self, uuid: uuid::Uuid) -> Value {
        let mut db = self.db.clone();
        for _ in 0..200 {
            if let Some(event) = Event::filter_by_uuid(uuid)
                .first()
                .exec(&mut db)
                .await
                .unwrap()
            {
                return serde_json::from_str(&event.properties).unwrap();
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the event never arrived");
    }
}

impl Drop for Setup {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

/// `PUT` to an upload URL, which carries no sign-in.
fn put_request(url: &str, bytes: Vec<u8>) -> Request<Body> {
    let path = url.split_once("://").unwrap().1;
    let path = &path[path.find('/').unwrap()..];
    Request::put(path)
        .header(header::CONTENT_LENGTH, bytes.len())
        .body(Body::from(bytes))
        .unwrap()
}

/// posthog-js's frame where the fixture makes its error.
fn frame(chunk_id: &str, function: &str) -> Value {
    json!({ "platform": "web:javascript", "filename": "https://shop.example/assets/error-button.js",
        "function": function, "in_app": true, "lineno": 1,
        "colno": CHUNK.find("new Error").unwrap() + 1, "chunk_id": chunk_id })
}

#[tokio::test(flavor = "multi_thread")]
async fn releases_as_the_cli_makes_them() {
    let setup = Setup::new(1 << 30).await;
    let hash = sha512(&["shop", "abc123"]);
    let (status, _) = setup
        .cli(
            Method::GET,
            &format!("error_tracking/releases/hash/{hash}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let body = json!({ "metadata": { "git": { "commit_id": "abc123", "remote_url": "https://bot:secret@github.com/a/shop.git", "branch": "main" } },
        "hash_id": hash, "version": "abc123", "project": "shop" });
    let (status, release) = setup
        .cli(Method::POST, "error_tracking/releases", Some(body.clone()))
        .await;
    assert_eq!(status, StatusCode::CREATED, "{release}");
    assert_eq!(
        (release["project"].clone(), release["team_id"].clone()),
        (json!("shop"), json!(setup.number))
    );
    let (status, again) = setup
        .cli(Method::POST, "error_tracking/releases", Some(body))
        .await;
    assert_eq!(
        (status, again["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("release_hash_in_use"))
    );
    let (status, found) = setup
        .cli(
            Method::GET,
            &format!("error_tracking/releases/hash/{hash}"),
            None,
        )
        .await;
    assert_eq!(
        (status, found["id"].clone()),
        (StatusCode::OK, release["id"].clone())
    );
    let (status, missing) = setup
        .cli(
            Method::POST,
            "error_tracking/releases",
            Some(json!({ "project": "shop" })),
        )
        .await;
    assert_eq!(
        (status, missing["detail"].clone()),
        (StatusCode::BAD_REQUEST, json!("Version is required"))
    );
    let (status, page) = setup
        .cli(Method::GET, "error_tracking/releases/?project=shop", None)
        .await;
    assert_eq!((status, page["count"].clone()), (StatusCode::OK, json!(1)));

    // An exception that names the release by id gets cymbal's `$exception_release` and `$app_*`.
    let properties = setup
        .capture(json!([]), json!({ "$release_id": release["id"] }))
        .await;
    assert_eq!(properties["$exception_release"]["version"], "abc123");
    assert_eq!(
        properties["$exception_release"]["metadata"]["git"]["remote_url"],
        "https://github.com/a/shop.git"
    );
    assert_eq!(
        (
            properties["$app_namespace"].clone(),
            properties["$app_version"].clone()
        ),
        (json!("shop"), json!("abc123"))
    );
    let unknown = setup
        .capture(json!([]), json!({ "$release_id": uuid::Uuid::now_v7() }))
        .await;
    assert!(unknown.get("$exception_release").is_none());

    let (status, _) = setup
        .cli(
            Method::DELETE,
            &format!(
                "error_tracking/releases/{}",
                release["id"].as_str().unwrap()
            ),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
}

#[tokio::test(flavor = "multi_thread")]
async fn uploads_follow_posthogs_rules() {
    let setup = Setup::new(1 << 30).await;
    let bytes = container(CHUNK);
    let id = setup
        .upload("00000-00000-00000", &bytes, "hash-1", true)
        .await;

    // The same content again needs nothing; other content needs force or skip_on_conflict.
    let entry = |hash: &str| json!([{ "chunk_id": "00000-00000-00000", "content_hash": hash, "content_length": bytes.len() }]);
    let check = |body: Value| {
        setup.cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_check_upload",
            Some(body),
        )
    };
    let (_, same) = check(json!({ "symbol_sets": entry("hash-1") })).await;
    assert_eq!(same["chunk_ids_to_upload"], json!([]));
    let (status, conflict) = check(json!({ "symbol_sets": entry("hash-2") })).await;
    assert_eq!(
        (status, conflict["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("content_hash_mismatch"))
    );
    assert_eq!(conflict["type"], "validation_error");
    let (_, skipped) =
        check(json!({ "symbol_sets": entry("hash-2"), "skip_on_conflict": true })).await;
    assert_eq!(skipped["chunk_ids_to_upload"], json!([]));
    let (status, both) =
        check(json!({ "symbol_sets": entry("hash-2"), "force": true, "skip_on_conflict": true }))
            .await;
    assert_eq!(
        (status, both["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("invalid_conflict_handling"))
    );
    let twice = json!([{ "chunk_id": "a" }, { "chunk_id": "a" }]);
    let (_, duplicate) = check(json!({ "symbol_sets": twice })).await;
    assert_eq!(duplicate["code"], "invalid_chunk_ids");
    let (_, unknown) =
        check(json!({ "symbol_sets": [{ "chunk_id": "b", "release_id": uuid::Uuid::now_v7() }] }))
            .await;
    assert_eq!(unknown["code"], "invalid_release_id");
    let big = json!([{ "chunk_id": "c", "content_length": 101 * 1024 * 1024 }]);
    let (_, big) = check(json!({ "symbol_sets": big })).await;
    assert_eq!(big["code"], "file_too_large");

    // A set bound to one release refuses another.
    let (_, first) = setup
        .cli(
            Method::POST,
            "error_tracking/releases",
            Some(json!({ "version": "1", "project": "shop" })),
        )
        .await;
    let (_, second) = setup
        .cli(
            Method::POST,
            "error_tracking/releases",
            Some(json!({ "version": "2", "project": "shop" })),
        )
        .await;
    let start = |release: &Value| json!({ "symbol_sets": [{ "chunk_id": "bound", "release_id": release["id"], "content_hash": "h", "content_length": 3 }] });
    let (status, _) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_start_upload",
            Some(start(&first)),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, mismatch) = check(start(&second)).await;
    assert_eq!(
        (status, mismatch["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("release_id_mismatch"))
    );

    // The upload URL: a wrong token, another length, and the multipart form of CLIs before 0.18.9.
    let (_, started) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_start_upload",
            Some(json!({ "symbol_sets": [{ "chunk_id": "form", "content_hash": "f", "content_length": bytes.len() }] })),
        )
        .await;
    let url = started["id_map"]["form"]["presigned_url"]["url"]
        .as_str()
        .unwrap()
        .to_owned();
    let wrong = url.replace("token=", "token=x");
    let (_, status, _) = setup.raw(put_request(&wrong, bytes.clone())).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (_, status, _) = setup.raw(put_request(&url, bytes[..10].to_vec())).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);
    let boundary = "oxtrail-boundary";
    let mut form = format!(
        "--{boundary}\r\nContent-Disposition: form-data; name=\"file\"; filename=\"file\"\r\nContent-Type: application/octet-stream\r\n\r\n"
    )
    .into_bytes();
    form.extend_from_slice(&bytes);
    form.extend_from_slice(format!("\r\n--{boundary}--\r\n").as_bytes());
    let path = &url[url.find("/api/").unwrap()..];
    let request = Request::post(path)
        .header(
            header::CONTENT_TYPE,
            format!("multipart/form-data; boundary={boundary}"),
        )
        .body(Body::from(form))
        .unwrap();
    let (_, status, _) = setup.raw(request).await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let form_id = started["id_map"]["form"]["symbol_set_id"].as_str().unwrap();
    let (status, _) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_finish_upload",
            Some(json!({ "content_hashes": { form_id: "f" } })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED);
    let (status, missing) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_finish_upload",
            Some(json!({ "content_hashes": { uuid::Uuid::now_v7().to_string(): "f" } })),
        )
        .await;
    assert_eq!(
        (status, missing["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("symbol_set_not_found"))
    );

    // Lists, one set, its download, and deletes, as PostHog's API has them.
    let (_, page) = setup
        .cli(
            Method::GET,
            "error_tracking/symbol_sets/?ref=00000-00000-00000&limit=1",
            None,
        )
        .await;
    assert_eq!(page["results"][0]["id"], json!(id));
    assert_eq!(page["results"][0]["has_uploaded_file"], true);
    let (_, valid) = setup
        .cli(
            Method::GET,
            "error_tracking/symbol_sets/?status=valid",
            None,
        )
        .await;
    assert_eq!(valid["count"], 2);
    let (_, one) = setup
        .cli(
            Method::GET,
            &format!("error_tracking/symbol_sets/{id}"),
            None,
        )
        .await;
    assert_eq!(one["ref"], "00000-00000-00000");
    let (_, download) = setup
        .cli(
            Method::GET,
            &format!("error_tracking/symbol_sets/{id}/download"),
            None,
        )
        .await;
    let url = download["url"].as_str().unwrap();
    let (_, status, downloaded) = setup
        .send(Method::GET, &url[url.find("/api/").unwrap()..], &[], None)
        .await;
    assert_eq!((status, downloaded == bytes), (StatusCode::OK, true));
    let (status, _) = setup
        .cli(
            Method::DELETE,
            &format!("error_tracking/symbol_sets/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    let (_, deleted) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_delete",
            Some(json!({ "ids": [form_id] })),
        )
        .await;
    assert_eq!(deleted, json!({ "deleted": 1 }));
    let (_, bad) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_delete",
            Some(json!({ "ids": ["x"] })),
        )
        .await;
    assert_eq!(bad["detail"], "ids must be valid UUIDs");
    let (_, left) = setup
        .cli(Method::GET, "error_tracking/symbol_sets", None)
        .await;
    assert_eq!(left["count"], 1, "the pending set bound to a release stays");
}

#[tokio::test(flavor = "multi_thread")]
async fn storage_is_bounded() {
    let setup = Setup::new(1024).await;
    let (status, full) = setup
        .cli(
            Method::POST,
            "error_tracking/symbol_sets/bulk_start_upload",
            Some(json!({ "symbol_sets": [{ "chunk_id": "big", "content_hash": "h", "content_length": 2048 }] })),
        )
        .await;
    assert_eq!(
        (status, full["code"].clone()),
        (StatusCode::BAD_REQUEST, json!("storage_full"))
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn frames_resolve_and_fingerprint_on_the_original_source() {
    let setup = Setup::new(1 << 30).await;
    let before = setup
        .capture(json!([frame("00000-00000-00000", "e")]), json!({}))
        .await;
    let unresolved = &before["$exception_list"][0]["stacktrace"]["frames"][0];
    assert_eq!(
        before["$exception_list"][0]["stacktrace"]["type"],
        "resolved"
    );
    assert_eq!(
        unresolved["resolve_failure"],
        "No sourcemap uploaded for chunk id: 00000-00000-00000"
    );
    assert!(
        unresolved.get("resolved_name").is_none(),
        "past column 300 it reads as minified"
    );
    assert_eq!(unresolved["resolved"], false);

    setup
        .upload("00000-00000-00000", &container(CHUNK), "hash-1", true)
        .await;
    // Another build: the same code with other minified names, under another chunk id.
    let renamed = CHUNK
        .replace("function e(){", "function x(){")
        .replace("()=>e()", "()=>x()");
    setup
        .upload("11111-11111-11111", &container(&renamed), "hash-2", true)
        .await;

    let after = setup
        .capture(json!([frame("00000-00000-00000", "e")]), json!({}))
        .await;
    let resolved = &after["$exception_list"][0]["stacktrace"]["frames"][0];
    assert_eq!(resolved["resolved_name"], "throwException");
    assert_eq!(resolved["source"], "../../src/error-button.tsx");
    assert_eq!(
        (resolved["line"].clone(), resolved["column"].clone()),
        (json!(4), json!(19))
    );
    assert_eq!(
        (resolved["resolved"].clone(), resolved["in_app"].clone()),
        (json!(true), json!(true))
    );
    assert_eq!(
        resolved["junk_drawer"]["raw_frame"]["chunk_id"],
        "00000-00000-00000"
    );
    assert_eq!(after["$exception_functions"], json!(["throwException"]));
    assert_ne!(
        after["$exception_fingerprint"],
        before["$exception_fingerprint"]
    );
    let other_build = setup
        .capture(json!([frame("11111-11111-11111", "x")]), json!({}))
        .await;
    assert_eq!(
        other_build["$exception_fingerprint"],
        after["$exception_fingerprint"]
    );

    // The context lines wait in the stack frame records, not on the event.
    assert!(resolved.get("context").is_none());
    let raw_id = resolved["raw_id"].as_str().unwrap();
    let mut found = Value::Null;
    for _ in 0..100 {
        let (_, frames) = setup
            .cli(
                Method::POST,
                "error_tracking/stack_frames/batch_get",
                Some(json!({ "raw_ids": [raw_id] })),
            )
            .await;
        if frames["results"]
            .as_array()
            .is_some_and(|results| !results.is_empty())
        {
            found = frames["results"][0].clone();
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert_eq!(found["symbol_set_ref"], "00000-00000-00000");
    assert_eq!(
        found["context"]["line"]["line"],
        "    const error = new Error('Exception created')"
    );
    assert_eq!(found["contents"]["resolved_name"], "throwException");

    // A position the map has no token for stays minified, with cymbal's reason.
    let mut lost = frame("00000-00000-00000", "e");
    lost["lineno"] = json!(2);
    lost["colno"] = json!(1);
    let missed = setup.capture(json!([lost]), json!({})).await;
    let missed = &missed["$exception_list"][0]["stacktrace"]["frames"][0];
    assert_eq!(
        missed["resolve_failure"],
        "Token not found for frame: e:2:1"
    );
    assert!(missed.get("resolved_name").is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_set_never_loses_the_event() {
    let setup = Setup::new(1 << 30).await;
    let mut broken = container(CHUNK);
    let end = broken.len();
    broken.truncate(end - 40);
    setup
        .upload("00000-00000-00000", &broken, "hash-1", true)
        .await;
    let properties = setup
        .capture(json!([frame("00000-00000-00000", "e")]), json!({}))
        .await;
    let frame = &properties["$exception_list"][0]["stacktrace"]["frames"][0];
    assert!(
        frame["resolve_failure"]
            .as_str()
            .unwrap()
            .starts_with("Invalid source map: JSDataError"),
        "{frame}"
    );
    let mut reason = Value::Null;
    for _ in 0..100 {
        let (_, sets) = setup
            .cli(Method::GET, "error_tracking/symbol_sets", None)
            .await;
        reason = sets["results"][0]["failure_reason"].clone();
        if !reason.is_null() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        reason.as_str().unwrap().starts_with("JSDataError"),
        "{reason}"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn sentry_frames_resolve_by_their_debug_id() {
    let setup = Setup::new(1 << 30).await;
    let debug_id = "c941f8e0-7a8b-4a1f-9d1e-0f1e2d3c4b5a";
    setup
        .upload(debug_id, &container(CHUNK), "hash-1", true)
        .await;
    let url = "https://shop.example/assets/error-button.js";
    let event = json!({
        "event_id": "6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d", "platform": "javascript", "level": "error",
        "exception": { "values": [{ "type": "Error", "value": "Exception created",
            "stacktrace": { "frames": [{ "filename": url, "abs_path": url, "function": "e", "in_app": true,
                "lineno": 1, "colno": CHUNK.find("new Error").unwrap() + 1 }] } }] },
        "debug_meta": { "images": [{ "type": "sourcemap", "code_file": url, "debug_id": debug_id }] },
        "sdk": { "name": "sentry.javascript.browser", "version": "10.0.0" }
    });
    let path = format!("/api/{}/store/?sentry_key={}", setup.number, setup.token);
    let (_, status, _) = setup.send(Method::POST, &path, &[], Some(event)).await;
    assert_eq!(status, StatusCode::OK);
    let properties = setup
        .stored(uuid::Uuid::parse_str("6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c7d").unwrap())
        .await;
    let frame = &properties["$exception_list"][0]["stacktrace"]["frames"][0];
    assert_eq!(frame["resolved_name"], "throwException");
    assert_eq!(frame["source"], "../../src/error-button.tsx");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_event_resolution_would_oversize_keeps_its_raw_frames() {
    let setup = Setup::new(1 << 30).await;
    setup
        .upload("00000-00000-00000", &container(CHUNK), "hash-1", true)
        .await;
    let frames: Vec<Value> = (0..3_000)
        .map(|_| frame("00000-00000-00000", "e"))
        .collect();
    let properties = setup.capture(json!(frames), json!({})).await;
    let stack = &properties["$exception_list"][0]["stacktrace"];
    assert_eq!(stack["type"], "raw");
    assert_eq!(stack["frames"].as_array().unwrap().len(), 3_000);
}
