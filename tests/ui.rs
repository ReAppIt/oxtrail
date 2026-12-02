//! The UI built into the binary: the real build when `vp run build` ran first, else the placeholder.

use axum::body::Body;
use axum::http::{Method, Request, StatusCode, header};
use http_body_util::BodyExt;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use tower::ServiceExt;

async fn get(app: &axum::Router, method: Method, path: &str) -> (StatusCode, String, String) {
    let request = Request::builder()
        .method(method)
        .uri(path)
        .body(Body::empty())
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let cache = response
        .headers()
        .get(header::CACHE_CONTROL)
        .map(|value| value.to_str().unwrap().to_owned())
        .unwrap_or_default();
    let body = response.into_body().collect().await.unwrap().to_bytes();
    (status, cache, String::from_utf8_lossy(&body).into_owned())
}

#[tokio::test]
async fn pages_get_the_app_and_unknown_files_do_not() {
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    let app = router(AppState::new(db, events));

    let (status, cache, index) = get(&app, Method::GET, "/").await;
    assert_eq!((status, cache.as_str()), (StatusCode::OK, "no-cache"));
    assert!(index.contains("<title>Oxtrail</title>"), "{index}");
    // A page the UI's router shows gets the same document.
    assert_eq!(get(&app, Method::GET, "/projects/1/events").await.2, index);

    for path in [
        "/favicon.ico",
        "/static/notes.txt",
        "/assets/missing.js",
        "/api/not-a-route/",
    ] {
        assert_eq!(
            get(&app, Method::GET, path).await.0,
            StatusCode::NOT_FOUND,
            "{path}"
        );
    }
    assert_eq!(get(&app, Method::POST, "/").await.0, StatusCode::NOT_FOUND);

    // With the real build, its hashed files are served and cached for good.
    if let Some(start) = index.find("/assets/") {
        let asset = &index[start..start + index[start..].find('"').unwrap()];
        let (status, cache, _) = get(&app, Method::GET, asset).await;
        assert_eq!(
            (status, cache.as_str()),
            (StatusCode::OK, "public, max-age=31536000, immutable")
        );
        // The bundled packages' licenses, as text.
        let request = Request::get("/licenses.md").body(Body::empty()).unwrap();
        let response = app.clone().oneshot(request).await.unwrap();
        assert_eq!(response.status(), StatusCode::OK);
        assert_eq!(
            response.headers()[header::CONTENT_TYPE],
            "text/plain; charset=utf-8"
        );
        let body = response.into_body().collect().await.unwrap().to_bytes();
        assert!(String::from_utf8_lossy(&body).contains("## react "));
    }
}
