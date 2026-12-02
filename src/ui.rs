//! The dashboard (`apps/app`), built into the binary.

use axum::http::{Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use include_dir::{Dir, include_dir};

static DIST: Dir<'static> = include_dir!("$CARGO_MANIFEST_DIR/apps/app/dist");

/// A built file, or `index.html` for any other page so the UI's router can show it.
/// Everything else is 404, so unknown SDK and API calls never get the page.
pub async fn serve(method: Method, uri: Uri) -> Response {
    if uri.path().starts_with("/api/") {
        return crate::api::not_served(uri.path());
    }
    if method != Method::GET && method != Method::HEAD {
        return StatusCode::NOT_FOUND.into_response();
    }
    let path = uri.path().trim_start_matches('/');
    if let Some(file) = DIST.get_file(path).filter(|_| !path.is_empty()) {
        // Vite names everything under assets/ by its content hash.
        let immutable = path.starts_with("assets/");
        return file_response(path, file.contents(), immutable);
    }
    let last_segment = path.rsplit('/').next().unwrap_or_default();
    if last_segment.contains('.') {
        return StatusCode::NOT_FOUND.into_response();
    }
    match DIST.get_file("index.html") {
        Some(index) => file_response("index.html", index.contents(), false),
        None => StatusCode::NOT_FOUND.into_response(),
    }
}

fn file_response(path: &str, contents: &'static [u8], immutable: bool) -> Response {
    // The license notices (`licenses.md`, and `rust-licenses.md` in the image) read as text in the browser.
    let mime = if path.ends_with(".md") {
        "text/plain; charset=utf-8"
            .parse()
            .expect("a valid mime type")
    } else {
        mime_guess::from_path(path).first_or_octet_stream()
    };
    let cache = if immutable {
        "public, max-age=31536000, immutable"
    } else {
        "no-cache"
    };
    (
        [
            (header::CONTENT_TYPE, mime.as_ref().to_owned()),
            (header::CACHE_CONTROL, cache.to_owned()),
        ],
        contents,
    )
        .into_response()
}
