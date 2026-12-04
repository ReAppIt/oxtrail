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

/// `tests/fixtures/dsym/shop.dwarf`, the DWARF file of the fixture's dSYM, and its UUID.
const DWARF: &[u8] = include_bytes!("fixtures/dsym/shop.dwarf");
const UUID: &str = "CC0BB073-860F-37F7-8D88-5CA66DD237DA";
/// Where the fixture's image is loaded in these tests' events.
const IMAGE: u64 = 0x1_0400_0000;

/// A dSYM set as `dsym upload` makes one: the DWARF file deflated as `dwarf` in a ZIP, in a container.
fn dsym(dwarf: &[u8]) -> Vec<u8> {
    use std::io::Write as _;
    let mut encoder =
        flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(dwarf).unwrap();
    let deflated = encoder.finish().unwrap();
    let mut crc = flate2::Crc::new();
    crc.update(dwarf);
    let mut zip = b"PK\x03\x04".to_vec();
    for half in [20u16, 0, 8, 0, 0] {
        zip.extend(half.to_le_bytes());
    }
    for word in [crc.sum(), deflated.len() as u32, dwarf.len() as u32] {
        zip.extend(word.to_le_bytes());
    }
    zip.extend(5u16.to_le_bytes());
    zip.extend(0u16.to_le_bytes());
    zip.extend(b"dwarf");
    zip.extend(deflated);
    write_symbol_data(posthog_symbol_data::AppleDsym { data: zip }).unwrap()
}

fn hex(address: u64) -> String {
    format!("{address:#018x}")
}

/// posthog-ios 4.2.1's frames of the fixture's `checkOut`, called from `main` (the example's shape).
fn ios_frames(module: &str) -> Value {
    json!([
        { "platform": "apple", "module": "dyld", "package": "/usr/lib/dyld", "function": "start",
          "image_addr": "0x000000018e523000", "symbol_addr": "0x000000018e553380",
          "instruction_addr": "0x000000018e554d7c", "in_app": false },
        { "platform": "apple", "module": module, "package": format!("/tmp/Shop.app/{module}"),
          "function": "main", "image_addr": hex(IMAGE), "instruction_addr": hex(IMAGE + 0x760), "in_app": true },
        { "platform": "apple", "module": module, "package": format!("/tmp/Shop.app/{module}"),
          "function": "$s11ShopFixture0A0O8checkOutyS2iFZ", "image_addr": hex(IMAGE),
          "instruction_addr": hex(IMAGE + 0x90c), "in_app": true },
    ])
}

fn ios_properties(frames: Value) -> Value {
    json!({ "$lib": "posthog-ios", "$lib_version": "4.2.1",
        "$exception_list": [{ "type": "PaymentError", "module": "ShopFixture", "thread_id": 259,
            "value": "Payment provider unreachable",
            "mechanism": { "type": "generic", "handled": true, "synthetic": true },
            "stacktrace": { "type": "raw", "frames": frames } }],
        "$debug_images": [{ "debug_id": UUID, "image_addr": hex(IMAGE), "image_vmaddr": "0x0000000100000000",
            "image_size": 16384, "type": "macho" }] })
}

/// sentry-cocoa 9.35.0's `capture(error:)` of the same error: the stack in `threads`, no names.
fn sentry_cocoa(event_id: &str, debug_id: &str) -> Value {
    let shop = "/tmp/Shop.app/shop";
    json!({ "event_id": event_id, "platform": "cocoa", "level": "error",
        "sdk": { "name": "sentry.cocoa", "version": "9.35.0" },
        "exception": { "values": [{ "type": "ShopFixture.PaymentError", "value": "Payment provider unreachable (Code: 1)",
            "mechanism": { "type": "NSError", "meta": { "ns_error": { "code": 1, "domain": "ShopFixture.PaymentError" } } } }] },
        "threads": { "values": [{ "id": 0, "current": true, "crashed": false, "stacktrace": { "frames": [
            { "package": "dyld", "instruction_addr": "0x000000018e554d7c", "image_addr": "0x000000018e523000", "in_app": false },
            { "package": shop, "instruction_addr": hex(IMAGE + 0x760), "image_addr": hex(IMAGE), "in_app": false },
            { "package": shop, "instruction_addr": hex(IMAGE + 0x930), "image_addr": hex(IMAGE), "in_app": false }] } }] },
        "debug_meta": { "images": [
            { "type": "macho", "debug_id": "D8104ED6-185E-3A2F-AD71-B91EDDBE2598", "image_addr": "0x000000018e523000",
              "image_size": 785540, "code_file": "dyld" },
            { "type": "macho", "debug_id": debug_id, "image_addr": hex(IMAGE), "image_size": 16384, "code_file": shop }] } })
}

impl Setup {
    /// Sends one `$exception` with `properties` under `token`; returns its stored properties.
    async fn exception(&self, token: &str, properties: Value) -> Value {
        let uuid = uuid::Uuid::now_v7();
        let body = json!({ "api_key": token, "batch": [{
            "event": "$exception", "distinct_id": "ann", "uuid": uuid, "properties": properties }] });
        let (_, status, _) = self.send(Method::POST, "/batch/", &[], Some(body)).await;
        assert_eq!(status, StatusCode::OK);
        self.stored(uuid).await
    }

    async fn sentry(&self, event: Value) -> Value {
        let uuid = uuid::Uuid::parse_str(event["event_id"].as_str().unwrap()).unwrap();
        let path = format!("/api/{}/store/?sentry_key={}", self.number, self.token);
        let (_, status, _) = self.send(Method::POST, &path, &[], Some(event)).await;
        assert_eq!(status, StatusCode::OK);
        self.stored(uuid).await
    }

    /// The set once its index is built or its build failed (the build runs after the upload answers).
    async fn built(&self, id: &str) -> oxtrail::models::ErrorSymbolSet {
        let id = uuid::Uuid::parse_str(id).unwrap();
        let mut db = self.db.clone();
        for _ in 0..3_000 {
            let set = oxtrail::models::ErrorSymbolSet::filter_by_id(id)
                .first()
                .exec(&mut db)
                .await
                .unwrap()
                .unwrap();
            if set.index_size.is_some() || set.failure_reason.is_some() {
                return set;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("the index was never built");
    }

    /// The records `batch_get` answers for `body`, once there are `count`: they are written after their event.
    async fn records(&self, body: Value, count: usize) -> Vec<Value> {
        let mut results = Vec::new();
        for _ in 0..200 {
            let (status, records) = self
                .cli(
                    Method::POST,
                    "error_tracking/stack_frames/batch_get",
                    Some(body.clone()),
                )
                .await;
            assert_eq!(status, StatusCode::OK, "{records}");
            results = records["results"].as_array().cloned().unwrap_or_default();
            if results.len() >= count {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        results
    }

    fn index_files(&self) -> Vec<String> {
        let mut found = Vec::new();
        for project in std::fs::read_dir(&self.dir).into_iter().flatten().flatten() {
            for file in std::fs::read_dir(project.path())
                .into_iter()
                .flatten()
                .flatten()
            {
                let name = file.file_name().into_string().unwrap();
                if name.contains(".index") {
                    found.push(name);
                }
            }
        }
        found
    }
}

fn frames(properties: &Value) -> &Vec<Value> {
    properties["$exception_list"][0]["stacktrace"]["frames"]
        .as_array()
        .unwrap()
}

#[tokio::test(flavor = "multi_thread")]
async fn apple_frames_resolve_against_an_uploaded_dsym() {
    let setup = Setup::new(1 << 30).await;
    let bytes = dsym(DWARF);
    let id = setup.upload(UUID, &bytes, "hash-1", true).await;
    let set = setup.built(&id).await;
    assert_eq!(set.failure_reason, None);
    let index = set.index_size.unwrap();
    assert!(index > 0);
    assert_eq!(setup.index_files(), [format!("{id}.index")]);

    let mut ios = ios_frames("shop");
    ios.as_array_mut()
        .unwrap()
        .push(json!({ "platform": "apple", "module": "shop",
        "image_addr": hex(IMAGE), "instruction_addr": hex(IMAGE + 0xa48), "in_app": true }));
    let properties = setup.exception(&setup.token, ios_properties(ios)).await;
    let stack = &properties["$exception_list"][0]["stacktrace"];
    assert_eq!(stack["type"], "resolved");
    let resolved = frames(&properties);
    let names: Vec<(&str, &str, u64)> = resolved
        .iter()
        .map(|frame| {
            (
                frame["resolved_name"].as_str().unwrap_or("-"),
                frame["source"].as_str().unwrap_or("-"),
                frame["line"].as_u64().unwrap_or(0),
            )
        })
        .collect();
    assert_eq!(
        names,
        [
            ("start", "dyld +0x000000018e523000", 0),
            ("main", "Shop.swift", 16),
            ("Shop.checkOut(_:)", "Shop.swift", 4),
            ("fee", "fee.c", 7),
            ("surcharge", "fee.c", 2),
        ]
    );
    assert_eq!(
        resolved[0]["resolve_failure"],
        "No matching debug image found for frame"
    );
    assert_eq!(
        resolved[2]["mangled_name"],
        "$s11ShopFixture0A0O8checkOutyS2iFZ"
    );
    assert_eq!(
        (&resolved[2]["lang"], &resolved[2]["module"]),
        (&json!("swift"), &json!("shop"))
    );
    assert_eq!(
        (&resolved[3]["lang"], &resolved[2]["resolved"]),
        (&json!("c"), &json!(true))
    );
    let ids: Vec<&str> = resolved
        .iter()
        .map(|frame| frame["raw_id"].as_str().unwrap())
        .collect();
    assert!(ids[3].ends_with("/0") && ids[4].ends_with("/1"));
    assert_eq!(
        ids[3].split('/').next(),
        ids[4].split('/').next(),
        "one raw frame, two levels"
    );
    assert_eq!(
        properties["$exception_functions"],
        json!(["main", "Shop.checkOut(_:)", "fee", "surcharge"])
    );
    let records = setup.records(json!({ "raw_ids": ids }), 4).await;
    assert_eq!(records.len(), 4, "a record per resolved level");

    // A return address is looked up one byte back: the call ending `fee` at 0xa58 is `fee`'s, not `legacyFee`'s.
    let boundary = json!([{ "platform": "apple", "module": "shop", "image_addr": hex(IMAGE),
        "instruction_addr": hex(IMAGE + 0xa58), "in_app": true }]);
    let properties = setup
        .exception(&setup.token, ios_properties(boundary))
        .await;
    assert_eq!(frames(&properties)[0]["resolved_name"], "fee");

    // Deleting the set deletes its index; later events fall back to cymbal's failure frame.
    let (status, _) = setup
        .cli(
            Method::DELETE,
            &format!("error_tracking/symbol_sets/{id}"),
            None,
        )
        .await;
    assert_eq!(status, StatusCode::NO_CONTENT);
    assert!(setup.index_files().is_empty());
    let properties = setup
        .exception(&setup.token, ios_properties(ios_frames("shop")))
        .await;
    assert_eq!(
        frames(&properties)[2]["resolve_failure"],
        format!("No dSYM uploaded for debug_id: {UUID}")
    );
    assert_eq!(
        frames(&properties)[2]["resolved_name"],
        "$s11ShopFixture0A0O8checkOutyS2iFZ"
    );
}

/// One event's records are written in statements of 100: every resolved level of 212 frames is kept.
#[tokio::test(flavor = "multi_thread")]
async fn an_events_records_past_one_statement_are_all_kept() {
    let setup = Setup::new(1 << 30).await;
    let id = setup.upload(UUID, &dsym(DWARF), "hash-1", true).await;
    setup.built(&id).await;
    let stack: Vec<Value> = (0x724..=0xa70)
        .step_by(4)
        .map(|offset| {
            json!({ "platform": "apple", "module": "shop", "image_addr": hex(IMAGE),
            "instruction_addr": hex(IMAGE + offset), "in_app": true })
        })
        .collect();
    let properties = setup
        .exception(&setup.token, ios_properties(json!(stack)))
        .await;
    let resolved = frames(&properties)
        .iter()
        .filter(|frame| frame["resolved"] == true)
        .count();
    assert!(resolved > 200, "{resolved} resolved levels");
    let records = setup.records(json!({ "symbol_set": id }), resolved).await;
    assert_eq!(records.len(), resolved);
}

/// The iOS example's pair: posthog-ios and sentry-cocoa report one error; with the dSYM they are one issue, and
/// Sentry's `release` names the event's release and the issue's latest one, as a stack in `threads` resolves.
#[tokio::test(flavor = "multi_thread")]
async fn posthog_ios_and_sentry_cocoa_share_an_issue_with_the_dsym() {
    let without = Setup::new(1 << 30).await;
    let ios = without
        .exception(&without.token, ios_properties(ios_frames("shop")))
        .await;
    let sentry = without
        .sentry(sentry_cocoa("6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c90", UUID))
        .await;
    assert_ne!(ios["$exception_issue_id"], sentry["$exception_issue_id"]);

    let setup = Setup::new(1 << 30).await;
    let id = setup.upload(UUID, &dsym(DWARF), "hash-1", true).await;
    assert_eq!(setup.built(&id).await.failure_reason, None);
    let (status, release) = setup
        .cli(
            Method::POST,
            "error_tracking/releases",
            Some(json!({ "version": "1.2", "project": "shop" })),
        )
        .await;
    assert_eq!(status, StatusCode::CREATED, "{release}");
    let mut released = sentry_cocoa("6b3a1f0c9d2e4a7b8c1d2e3f4a5b6c91", &UUID.to_lowercase());
    released["release"] = json!("shop@1.2");
    let ios = setup
        .exception(&setup.token, ios_properties(ios_frames("shop")))
        .await;
    let sentry = setup.sentry(released).await;
    assert_eq!(
        ios["$exception_fingerprint"],
        sentry["$exception_fingerprint"]
    );
    assert_eq!(ios["$exception_issue_id"], sentry["$exception_issue_id"]);
    let named = |properties: &Value| -> Vec<Value> {
        frames(properties)
            .iter()
            .map(|frame| frame["resolved_name"].clone())
            .collect()
    };
    assert_eq!(
        named(&sentry)[1..],
        [json!("main"), json!("Shop.checkOut(_:)")]
    );
    assert_eq!(sentry["$exception_types"], json!(["PaymentError"]));
    assert_eq!(sentry["$debug_images"][1]["debug_id"], UUID);
    assert_eq!(
        frames(&sentry)[0]["resolve_failure"],
        "No dSYM uploaded for debug_id: D8104ED6-185E-3A2F-AD71-B91EDDBE2598"
    );
    assert_eq!(
        (&sentry["$app_namespace"], &sentry["$app_version"]),
        (&json!("shop"), &json!("1.2"))
    );
    assert_eq!(sentry["$exception_release"]["id"], release["id"]);
    let issue = sentry["$exception_issue_id"].as_str().unwrap();
    let (_, issue) = setup
        .cli(
            Method::GET,
            &format!("error_tracking/issues/{issue}/"),
            None,
        )
        .await;
    assert_eq!(issue["latest_release"]["id"], release["id"]);
}

/// A project's dSYM never resolves another project's frames, under the same debug id.
#[tokio::test(flavor = "multi_thread")]
async fn a_dsym_resolves_only_its_own_projects_frames() {
    let setup = Setup::new(1 << 30).await;
    let id = setup.upload(UUID, &dsym(DWARF), "hash-1", true).await;
    setup.built(&id).await;
    let (_, other) = setup
        .dashboard(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "Other" })),
        )
        .await;
    let other = other["api_token"].as_str().unwrap().to_owned();
    let theirs = setup
        .exception(&other, ios_properties(ios_frames("shop")))
        .await;
    assert_eq!(
        frames(&theirs)[2]["resolve_failure"],
        format!("No dSYM uploaded for debug_id: {UUID}")
    );
    let ours = setup
        .exception(&setup.token, ios_properties(ios_frames("shop")))
        .await;
    assert_eq!(frames(&ours)[2]["resolved_name"], "Shop.checkOut(_:)");
    assert_ne!(theirs["$exception_issue_id"], ours["$exception_issue_id"]);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_broken_dsym_is_marked_and_another_kind_of_set_is_left_alone() {
    let setup = Setup::new(1 << 30).await;
    let mut damaged = DWARF.to_vec();
    damaged[..4].copy_from_slice(b"\0\0\0\0");
    let id = setup.upload(UUID, &dsym(&damaged), "hash-1", true).await;
    let set = setup.built(&id).await;
    assert_eq!(
        set.failure_reason.as_deref(),
        Some("Invalid debug file: Unknown file magic")
    );
    assert!(setup.index_files().is_empty());
    let properties = setup
        .exception(&setup.token, ios_properties(ios_frames("shop")))
        .await;
    assert_eq!(
        frames(&properties)[2]["resolve_failure"],
        "Failed to parse dSYM: Invalid debug file: Unknown file magic"
    );

    // A source map uploaded under an Apple debug id: the frame fails, the set keeps no failure.
    let other = "0A1B2C3D-0000-4000-8000-000000000001";
    let id = setup.upload(other, &container(CHUNK), "hash-2", true).await;
    let mut properties = ios_properties(ios_frames("shop"));
    properties["$debug_images"][0]["debug_id"] = json!(other);
    let properties = setup.exception(&setup.token, properties).await;
    assert_eq!(
        frames(&properties)[2]["resolve_failure"],
        "Failed to parse dSYM: Symbol set type 2 isn't a dSYM"
    );
    let mut db = setup.db.clone();
    let set = oxtrail::models::ErrorSymbolSet::filter_by_id(uuid::Uuid::parse_str(&id).unwrap())
        .first()
        .exec(&mut db)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(set.failure_reason, None);
}

/// The index counts toward `OXTRAIL_SYMBOL_SETS_MAX_GB`: a dSYM that fits and whose index wouldn't fails.
#[tokio::test(flavor = "multi_thread")]
async fn an_index_past_the_storage_bound_is_not_kept() {
    let bytes = dsym(DWARF);
    let setup = Setup::new(bytes.len() as u64 + 16).await;
    let id = setup.upload(UUID, &bytes, "hash-1", true).await;
    let reason = setup.built(&id).await.failure_reason.unwrap();
    assert!(
        reason.starts_with("Invalid debug file: its index of ")
            && reason.ends_with(" bytes would take symbol sets past OXTRAIL_SYMBOL_SETS_MAX_GB"),
        "{reason}"
    );
    assert!(setup.index_files().is_empty());
}

/// Earlier formulas (errors.md §1): an issue the previous version made keeps the events it would have
/// got, under its fingerprint; once the current fingerprint names an issue, that one wins.
#[tokio::test(flavor = "multi_thread")]
async fn issues_of_the_previous_formula_keep_their_events() {
    let setup = Setup::new(1 << 30).await;
    let mut db = setup.db.clone();
    let project = oxtrail::models::Project::filter_by_api_token(&setup.token)
        .first()
        .exec(&mut db)
        .await
        .unwrap()
        .unwrap();
    let issue = |fingerprint: &str| oxtrail::errors::ExceptionStep {
        fingerprint: fingerprint.to_owned(),
        name: "PaymentError".to_owned(),
        description: String::new(),
        severity: None,
        release: None,
        frames: Vec::new(),
        earlier: Vec::new(),
    };
    let link = |fingerprint: String| {
        let mut db = setup.db.clone();
        async move {
            match oxtrail::errors::store::link(&mut db, project.id, &issue(&fingerprint), 0, 0)
                .await
                .unwrap()
            {
                oxtrail::errors::store::Linked::Issue(id) => id.to_string(),
                oxtrail::errors::store::Linked::Suppressed => unreachable!(),
            }
        }
    };
    let previous = sha512(&[
        "PaymentError",
        "dyld",
        "start",
        "shop",
        "main",
        "shop",
        "$s11ShopFixture0A0O8checkOutyS2iFZ",
    ]);
    let old = link(previous.clone()).await;
    let first = setup
        .exception(&setup.token, ios_properties(ios_frames("shop")))
        .await;
    assert_eq!(first["$exception_fingerprint"], previous);
    assert_eq!(first["$exception_issue_id"], old);

    let (_, other) = setup
        .dashboard(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "Other" })),
        )
        .await;
    let fresh = setup
        .exception(
            other["api_token"].as_str().unwrap(),
            ios_properties(ios_frames("shop")),
        )
        .await;
    let current = fresh["$exception_fingerprint"].as_str().unwrap().to_owned();
    assert_ne!(current, previous);

    let new = link(current.clone()).await;
    let later = setup
        .exception(&setup.token, ios_properties(ios_frames("shop")))
        .await;
    assert_eq!(
        (
            &later["$exception_fingerprint"],
            &later["$exception_issue_id"]
        ),
        (&json!(current), &json!(new))
    );
}

/// An issue found through an earlier formula takes its events as one found directly does (errors.md §2) and gains no
/// fingerprint; merged with the current formula's issue and split from it again, each keeps its fingerprints' events.
#[tokio::test(flavor = "multi_thread")]
async fn an_earlier_formulas_issue_reopens_merges_and_splits_as_any() {
    let setup = Setup::new(1 << 30).await;
    let project = oxtrail::models::Project::filter_by_api_token(&setup.token)
        .first()
        .exec(&mut setup.db.clone())
        .await
        .unwrap()
        .unwrap();
    let api = async |method: Method, path: &str, body: Option<Value>| {
        let path = format!("/api/projects/{}/error_tracking/{path}", setup.number);
        let (status, answer) = setup.dashboard(method, &path, body).await;
        assert!(status.is_success(), "{path}: {status} {answer}");
        answer
    };
    let link = async |fingerprint: &str, at: i64| {
        let step = oxtrail::errors::ExceptionStep {
            fingerprint: fingerprint.to_owned(),
            name: "PaymentError".to_owned(),
            description: String::new(),
            severity: None,
            release: None,
            frames: Vec::new(),
            earlier: Vec::new(),
        };
        let mut db = setup.db.clone();
        match oxtrail::errors::store::link(&mut db, project.id, &step, at, at).await {
            Ok(oxtrail::errors::store::Linked::Issue(id)) => id.to_string(),
            _ => unreachable!(),
        }
    };
    for version in ["1.0", "1.1", "1.2"] {
        api(
            Method::POST,
            "releases/",
            Some(json!({ "version": version, "project": "shop" })),
        )
        .await;
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let ios = |version: &str| {
        let mut properties = ios_properties(ios_frames("shop"));
        properties["$app_namespace"] = json!("shop");
        properties["$app_version"] = json!(version);
        properties
    };
    let web = |version: &str| {
        json!({ "$lib": "web", "$app_namespace": "shop", "$app_version": version, "$exception_list": [{
            "type": "Error", "value": "Payment failed", "mechanism": { "handled": true },
            "stacktrace": { "type": "raw", "frames": [{ "platform": "web:javascript",
                "filename": "https://shop.example/app.js", "function": "pay", "lineno": 3, "colno": 5 }] } }] })
    };
    let previous = sha512(&[
        "PaymentError",
        "dyld",
        "start",
        "shop",
        "main",
        "shop",
        "$s11ShopFixture0A0O8checkOutyS2iFZ",
    ]);
    let hour = 3_600_000;
    let started = chrono::Utc::now().timestamp_millis();
    let old = link(&previous, started - 2 * hour).await;
    let first_seen = api(Method::GET, &format!("issues/{old}/"), None).await["first_seen"].clone();
    let send = async |version: &str| {
        let ios = setup.exception(&setup.token, ios(version)).await;
        assert_eq!(
            (&ios["$exception_fingerprint"], &ios["$exception_issue_id"]),
            (&json!(previous), &json!(old))
        );
        setup.exception(&setup.token, web(version)).await["$exception_issue_id"]
            .as_str()
            .unwrap()
            .to_owned()
    };
    let twin = send("1.1").await;
    let state = async |id: &str| {
        let issue = api(Method::GET, &format!("issues/{id}/"), None).await;
        (
            issue["status"].clone(),
            issue["resolved_until"].clone(),
            issue["latest_release"]["version"].clone(),
        )
    };
    let both = async |expected: (Value, Value, Value), step: &str| {
        assert_eq!(
            state(&old).await,
            expected,
            "found through the earlier formula, {step}"
        );
        assert_eq!(state(&twin).await, expected, "found directly, {step}");
    };
    both((json!("active"), Value::Null, json!("1.1")), "1.1 arrives").await;
    for id in [&old, &twin] {
        let body = json!({ "status": "resolved", "resolved_until": "new_release" });
        api(Method::PATCH, &format!("issues/{id}/"), Some(body)).await;
    }
    for version in ["1.0", "1.1"] {
        send(version).await;
        let expected = (json!("resolved"), json!("new_release"), json!("1.1"));
        both(expected, &format!("{version} after resolving")).await;
    }
    send("1.2").await;
    both((json!("active"), Value::Null, json!("1.2")), "1.2 arrives").await;

    let fingerprints = api(Method::GET, &format!("fingerprints/?issue_id={old}"), None).await;
    assert_eq!(fingerprints["count"], 1, "{fingerprints}");
    assert_eq!(fingerprints["results"][0]["fingerprint"], json!(previous));
    assert!(fingerprints["results"][0]["id"].is_string());
    assert_eq!(
        api(Method::GET, &format!("issues/{old}/"), None).await["first_seen"],
        first_seen
    );

    // The current formula's issue, merged into the earlier one's, then split off again.
    let (_, other) = setup
        .dashboard(
            Method::POST,
            "/api/projects/",
            Some(json!({ "name": "Other" })),
        )
        .await;
    let fresh = setup
        .exception(other["api_token"].as_str().unwrap(), ios("1.2"))
        .await;
    let current = fresh["$exception_fingerprint"].as_str().unwrap().to_owned();
    let new = link(&current, started - hour).await;
    let stored = setup.exception(&setup.token, ios("1.2")).await;
    assert_eq!(stored["$exception_issue_id"], json!(new));
    api(
        Method::POST,
        &format!("issues/{old}/merge/"),
        Some(json!({ "ids": [new] })),
    )
    .await;
    let merged = setup.exception(&setup.token, ios("1.2")).await;
    assert_eq!(
        (
            &merged["$exception_fingerprint"],
            &merged["$exception_issue_id"]
        ),
        (&json!(current), &json!(old))
    );
    let occurrences = async || {
        let body = json!({ "dateRange": { "date_from": "-1d" }, "status": "all" });
        let list = api(Method::POST, "query/issues/", Some(body)).await;
        let mut counts: Vec<(String, i64)> = list["results"]
            .as_array()
            .unwrap()
            .iter()
            .filter(|issue| issue["id"] != json!(twin))
            .map(|issue| {
                let id = issue["id"].as_str().unwrap().to_owned();
                (id, issue["aggregations"]["occurrences"].as_i64().unwrap())
            })
            .collect();
        counts.sort();
        counts
    };
    assert_eq!(occurrences().await, [(old.clone(), 6)]);
    assert_eq!(
        api(Method::GET, &format!("issues/{old}/"), None).await["first_seen"],
        first_seen
    );

    let split = api(
        Method::POST,
        &format!("issues/{old}/split/"),
        Some(json!({ "fingerprints": [{ "fingerprint": current }] })),
    )
    .await;
    let parted = split["new_issue_ids"][0].as_str().unwrap().to_owned();
    let mut expected = vec![(old.clone(), 4), (parted.clone(), 2)];
    expected.sort();
    assert_eq!(occurrences().await, expected);
    let later = setup.exception(&setup.token, ios("1.2")).await;
    assert_eq!(later["$exception_issue_id"], json!(parted));
}

/// An event's first 1,000 Apple frames and first 1,000 debug images are read; the rest are not.
#[tokio::test(flavor = "multi_thread")]
async fn apple_frames_and_debug_images_are_bounded() {
    let setup = Setup::new(1 << 30).await;
    let id = setup.upload(UUID, &dsym(DWARF), "hash-1", true).await;
    setup.built(&id).await;
    let checkout = json!({ "platform": "apple", "image_addr": hex(IMAGE), "instruction_addr": hex(IMAGE + 0x90c) });
    let mut properties = ios_properties(json!(vec![checkout; 1_001]));
    let properties = setup.exception(&setup.token, properties.take()).await;
    let resolved = frames(&properties);
    assert_eq!(resolved.len(), 1_001);
    assert_eq!(resolved[999]["resolved_name"], "Shop.checkOut(_:)");
    assert_eq!(
        resolved[1_000]["resolve_failure"],
        "Frames past the first 1000 of an event aren't resolved"
    );

    let other = |at: usize| {
        json!({ "debug_id": format!("00000000-0000-4000-8000-{at:012}"),
        "image_addr": hex(0x2000 * (at as u64 + 1)), "image_size": 0x1000, "type": "macho" })
    };
    for (count, resolves) in [(999, true), (1_000, false)] {
        let mut properties = ios_properties(ios_frames("shop"));
        let mut images: Vec<Value> = (0..count).map(other).collect();
        images.push(properties["$debug_images"][0].clone());
        properties["$debug_images"] = json!(images);
        let stored = setup.exception(&setup.token, properties).await;
        let frame = &frames(&stored)[2];
        match resolves {
            true => assert_eq!(
                frame["resolved_name"], "Shop.checkOut(_:)",
                "the 1,000th image"
            ),
            false => assert_eq!(
                frame["resolve_failure"],
                "No matching debug image found for frame"
            ),
        }
    }
}
