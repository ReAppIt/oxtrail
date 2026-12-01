//! posthog-js's lazy-loaded scripts (`/static/…`): redirected to the same files on npm, never hosted.

use axum::extract::{Path, RawQuery};
use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

/// The posthog-js release an unversioned request gets (the snippet's `array.js`); tests/sdk pins the same.
pub const DEFAULT_POSTHOG_JS: &str = "1.456.2";
const NPM_CDN: &str = "https://cdn.jsdelivr.net/npm/posthog-js@";

/// `/static/<version>/<file>.js` or `/static/<file>.js?v=<version>` to that file in posthog-js's npm `dist/`.
pub async fn redirect(Path(path): Path<String>, RawQuery(query): RawQuery) -> Response {
    let (version, file) = match path.split_once('/') {
        Some((version, file)) => (Some(version.to_owned()), file),
        None => (version_param(query.as_deref()), path.as_str()),
    };
    let pinned = version.is_some();
    let version = version.unwrap_or_else(|| DEFAULT_POSTHOG_JS.to_owned());
    if !is_version(&version) || !is_script(file) {
        return StatusCode::NOT_FOUND.into_response();
    }
    let cache = if pinned {
        "public, max-age=86400"
    } else {
        "public, max-age=300"
    };
    (
        StatusCode::FOUND,
        [
            (header::LOCATION, format!("{NPM_CDN}{version}/dist/{file}")),
            (header::CACHE_CONTROL, cache.to_owned()),
        ],
    )
        .into_response()
}

fn version_param(query: Option<&str>) -> Option<String> {
    form_urlencoded::parse(query?.as_bytes())
        .find(|(key, _)| key == "v")
        .map(|(_, value)| value.into_owned())
}

/// A release number such as `1.456.2` or `1.457.0-beta.1`.
fn is_version(version: &str) -> bool {
    let (release, pre) = match version.split_once('-') {
        Some((release, pre)) => (release, Some(pre)),
        None => (version, None),
    };
    release.split('.').count() == 3
        && release
            .split('.')
            .all(|part| !part.is_empty() && part.bytes().all(|b| b.is_ascii_digit()))
        && pre.is_none_or(|pre| {
            pre.ends_with(|c: char| c.is_ascii_alphanumeric())
                && pre
                    .bytes()
                    .all(|b| b.is_ascii_alphanumeric() || b == b'.' || b == b'-')
        })
}

/// A file name posthog-js loads, such as `surveys.js` or `array.full.js`: no folders.
fn is_script(file: &str) -> bool {
    file.strip_suffix(".js").is_some_and(|name| {
        name.starts_with(|c: char| c.is_ascii_alphanumeric())
            && name
                .bytes()
                .all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-' || b == b'.')
            && !name.contains("..")
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn versions_and_files() {
        for good in ["1.456.2", "1.457.0-beta.1", "10.0.0-rc1"] {
            assert!(is_version(good), "{good}");
        }
        for bad in [
            "",
            "1.456",
            "1.456.2.1",
            "latest",
            "1.x.0",
            "1.0.0-",
            "1.0.0-a/b",
        ] {
            assert!(!is_version(bad), "{bad}");
        }
        for good in [
            "surveys.js",
            "array.full.js",
            "web-vitals-with-attribution.js",
        ] {
            assert!(is_script(good), "{good}");
        }
        for bad in [
            ".js",
            "x.js.map",
            "a/b.js",
            "..js",
            "a..b.js",
            "Surveys.js",
            "x.css",
        ] {
            assert!(!is_script(bad), "{bad}");
        }
    }
}
