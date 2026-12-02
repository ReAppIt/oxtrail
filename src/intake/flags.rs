//! `/flags`, `/decide` and remote config `/array/<token>/config` (docs/compat/intake.md §3 and §4).
//! Oxtrail has no feature flags yet, so every project answers "no flags".

use axum::Json;
use axum::body::Bytes;
use axum::extract::{Path, State};
use axum::http::{HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use serde_json::{Map, Value, json};

use super::budget::Held;
use super::decode::{self, DecodeError};
use super::token;
use crate::clock::now_ms;
use crate::http::AppState;
use crate::models::Project;

/// Request bodies larger than this are refused before decoding.
pub const MAX_BODY_BYTES: usize = 2 * 1024 * 1024;
const MAX_DECODED_BYTES: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Route {
    Flags,
    Decide,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Shape {
    /// `flags`: a map of flag objects.
    V2,
    /// `featureFlags` and `featureFlagPayloads` maps.
    Legacy,
    /// `/decide` v1: `featureFlags` is an array of enabled keys.
    DecideKeys,
    /// `/decide` v2: `featureFlags` maps enabled keys only.
    DecideEnabled,
}

/// The remote config of a project with no flags or surveys; session recording and web vitals as
/// `project` sets them.
pub fn remote_config(project: Option<&Project>) -> Value {
    let recording = project
        .filter(|project| project.session_recording_opt_in == Some(true))
        .map_or(Value::Bool(false), |project| {
            json!({
                "endpoint": "/s/",
                "consoleLogRecordingEnabled": project.capture_console_log_opt_in.unwrap_or(true),
                "recorderVersion": "v2",
                "version": 1,
                "sampleRate": null,
                "minimumDurationMilliseconds": null,
                "linkedFlag": null,
                "networkPayloadCapture": null,
                "masking": null,
                "urlTriggers": [],
                "urlBlocklist": [],
                "eventTriggers": [],
                "triggerMatchType": null,
                "scriptConfig": null,
                "domains": [],
                "recordCanvas": false,
                "canvasFps": null,
                "canvasQuality": null,
            })
        });
    let performance = project
        .filter(|project| project.autocapture_web_vitals_opt_in == Some(true))
        .map_or(Value::Bool(false), |project| {
            json!({
                "network_timing": false,
                "web_vitals": true,
                "web_vitals_allowed_metrics": crate::api::web_vitals_metrics(project),
            })
        });
    json!({
        "supportedCompression": ["gzip", "gzip-js"],
        "hasFeatureFlags": false,
        "analytics": {"endpoint": "/i/v0/e/"},
        "elementsChainAsString": true,
        "autocapture_opt_out": false,
        "autocaptureExceptions": false,
        "captureDeadClicks": false,
        "capturePerformance": performance,
        "heatmaps": false,
        "sessionRecording": recording,
        "surveys": false,
        "productTours": false,
        "conversations": false,
        "logs": {"captureConsoleLogs": false},
        "errorTracking": {"autocaptureExceptions": false, "suppressionRules": []},
        "push": {"appIds": []},
        "defaultIdentifiedOnly": true,
        "siteApps": [],
    })
}

pub async fn flags(
    route: Route,
    State(state): State<AppState>,
    method: Method,
    uri: Uri,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    match method {
        Method::OPTIONS => {
            return (
                StatusCode::NO_CONTENT,
                [(header::ALLOW, "GET, POST, OPTIONS, HEAD")],
            )
                .into_response();
        }
        Method::HEAD => return StatusCode::OK.into_response(),
        Method::GET => {
            let mut body = flags_body(Shape::V2, None);
            if let Value::Object(object) = &mut body {
                let config = remote_config(None);
                for key in ["supportedCompression", "sessionRecording"] {
                    object.insert(key.into(), config[key].clone());
                }
                object.insert("config".into(), json!({"enable_collect_everything": true}));
                object.insert("toolbarParams".into(), json!({}));
                object.insert("isAuthenticated".into(), json!(false));
            }
            return Json(body).into_response();
        }
        Method::POST => {}
        _ => return StatusCode::METHOD_NOT_ALLOWED.into_response(),
    }

    let query: Vec<(String, String)> = uri
        .query()
        .map(|query| {
            form_urlencoded::parse(query.as_bytes())
                .into_owned()
                .collect()
        })
        .unwrap_or_default();
    let param = |name: &str| {
        query
            .iter()
            .find(|(key, _)| key == name)
            .map(|(_, value)| value.as_str())
    };
    let version = param("v").or_else(|| param("version"));
    let config = param("config").map(|value| matches!(value, "true" | "1"));

    let request = match decode_request(&headers, param("compression"), &body) {
        Ok(request) => request,
        Err(message) => {
            return (
                StatusCode::BAD_REQUEST,
                format!("Failed to decode request: {message}"),
            )
                .into_response();
        }
    };

    let token = ["token", "api_key", "$token"]
        .iter()
        .find_map(|key| request.get(*key).and_then(Value::as_str));
    let Some(token) = token else {
        return not_authenticated("not_authenticated", "No API token provided.");
    };
    let project = match token::validate(token) {
        Err(_) => None,
        Ok(()) => match state.tokens.project(token).await {
            Ok(project) => project,
            Err(error) => {
                tracing::error!(%error, "project lookup failed");
                return StatusCode::SERVICE_UNAVAILABLE.into_response();
            }
        },
    };
    let Some(project) = project else {
        return not_authenticated("authentication_failed", "Project API key invalid.");
    };
    let flags_disabled = request.get("disable_flags") == Some(&Value::Bool(true));
    let has_distinct_id = ["distinct_id", "$distinct_id"]
        .iter()
        .any(|key| matches!(request.get(*key), Some(Value::String(_) | Value::Number(_))));
    if !flags_disabled && !has_distinct_id {
        return (
            StatusCode::BAD_REQUEST,
            "The distinct_id field is missing from the request. Please include a valid identifier.",
        )
            .into_response();
    }

    let (shape, include_config) = shape(route, version, config);
    let config = include_config.then_some(&project);
    Json(flags_body(shape, config)).into_response()
}

pub async fn config(
    State(state): State<AppState>,
    method: Method,
    Path((token, file)): Path<(String, String)>,
) -> Response {
    if method == Method::OPTIONS {
        return (
            StatusCode::NO_CONTENT,
            [(header::ALLOW, "GET, OPTIONS, HEAD")],
        )
            .into_response();
    }
    if file != "config" && file != "config.js" {
        return StatusCode::NOT_FOUND.into_response();
    }
    if token.is_empty() {
        return StatusCode::UNAUTHORIZED.into_response();
    }
    if token.len() > 200
        || !token
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'-'))
    {
        return StatusCode::BAD_REQUEST.into_response();
    }
    let project = match state.tokens.project(&token).await {
        Ok(Some(project)) => project,
        Ok(None) => return StatusCode::NOT_FOUND.into_response(),
        Err(error) => {
            tracing::error!(%error, "project lookup failed");
            return StatusCode::SERVICE_UNAVAILABLE.into_response();
        }
    };

    let config = remote_config(Some(&project));
    let mut response = if file == "config" {
        Json(config).into_response()
    } else {
        // `token` is only letters, digits, `_` and `-` (checked above), so it is safe inside the quotes.
        let script = format!(
            "(function() {{\n  window._POSTHOG_REMOTE_CONFIG = window._POSTHOG_REMOTE_CONFIG || {{}};\n  window._POSTHOG_REMOTE_CONFIG['{token}'] = {{\n    config: {config},\n    siteApps: []\n  }}\n}})();"
        );
        ([(header::CONTENT_TYPE, "application/javascript")], script).into_response()
    };
    let headers = response.headers_mut();
    headers.insert(
        header::CACHE_CONTROL,
        HeaderValue::from_static("public, max-age=300"),
    );
    headers.insert(header::VARY, HeaderValue::from_static("Origin, Referer"));
    response
}

/// Picks the response shape from the path, `v` and `config` (§3 table).
fn shape(route: Route, version: Option<&str>, config: Option<bool>) -> (Shape, bool) {
    let version = version.map(|v| v.parse::<u32>().ok());
    match route {
        Route::Decide => {
            let shape = match version {
                None | Some(Some(0 | 1)) | Some(None) => Shape::DecideKeys,
                Some(Some(2)) => Shape::DecideEnabled,
                Some(Some(3)) => Shape::Legacy,
                Some(Some(_)) => Shape::V2,
            };
            (shape, true)
        }
        Route::Flags => match (version, config) {
            (None, None) => (Shape::V2, true),
            (Some(Some(v)), config) if v >= 2 => (Shape::V2, config.unwrap_or(false)),
            (_, config) => (Shape::Legacy, config.unwrap_or(false)),
        },
    }
}

/// The flags answer; with `config`, that project's remote config is merged in.
fn flags_body(shape: Shape, config: Option<&Project>) -> Value {
    let mut body = Map::new();
    body.insert("errorsWhileComputingFlags".into(), json!(false));
    match shape {
        Shape::V2 => {
            body.insert("flags".into(), json!({}));
        }
        Shape::Legacy => {
            body.insert("featureFlags".into(), json!({}));
            body.insert("featureFlagPayloads".into(), json!({}));
        }
        Shape::DecideKeys => {
            body.insert("featureFlags".into(), json!([]));
        }
        Shape::DecideEnabled => {
            body.insert("featureFlags".into(), json!({}));
        }
    }
    body.insert("requestId".into(), json!(uuid::Uuid::now_v7().to_string()));
    body.insert("evaluatedAt".into(), json!(now_ms()));
    if let Some(project) = config
        && let Value::Object(config) = remote_config(Some(project))
    {
        for (key, value) in config {
            body.entry(key).or_insert(value);
        }
    }
    Value::Object(body)
}

fn not_authenticated(code: &str, detail: &str) -> Response {
    (
        StatusCode::UNAUTHORIZED,
        Json(json!({
            "type": "authentication_error",
            "code": code,
            "detail": detail,
            "attr": null,
        })),
    )
        .into_response()
}

/// Reads a flags request body: JSON or text (maybe gzipped or base64), or a form with base64 `data`.
fn decode_request(
    headers: &HeaderMap,
    compression: Option<&str>,
    body: &[u8],
) -> Result<Map<String, Value>, String> {
    let content_type = headers
        .get(header::CONTENT_TYPE)
        .and_then(|value| value.to_str().ok())
        .unwrap_or("application/json");
    let media_type = content_type
        .split(';')
        .next()
        .unwrap_or_default()
        .trim()
        .to_ascii_lowercase();
    let text = match media_type.as_str() {
        "application/x-www-form-urlencoded" => {
            let data = form_urlencoded::parse(body)
                .find(|(key, _)| key == "data")
                .map(|(_, value)| value.into_owned())
                .ok_or("form has no data field")?;
            let bytes = decode::base64(&data).map_err(describe)?;
            String::from_utf8(bytes).map_err(|_| "data is not UTF-8".to_owned())?
        }
        "application/json" | "text/plain" => {
            let gzip = match compression.map(str::to_ascii_lowercase).as_deref() {
                None | Some("gzip" | "gzip-js") => compression.is_some(),
                Some("base64") => false,
                Some(other) => return Err(format!("unsupported compression {other}")),
            };
            let encoding = headers
                .get(header::CONTENT_ENCODING)
                .and_then(|value| value.to_str().ok());
            let encoding = if gzip { Some("gzip") } else { encoding };
            let text = decode::json_body(body, encoding, MAX_DECODED_BYTES, &mut Held::default())
                .map_err(describe)?;
            if serde_json::from_str::<Value>(&text).is_ok() {
                text
            } else {
                let bytes = decode::base64(&text).map_err(describe)?;
                String::from_utf8(bytes).map_err(|_| "body is not UTF-8".to_owned())?
            }
        }
        other => return Err(format!("unsupported content type {other}")),
    };
    match serde_json::from_str(&text) {
        Ok(Value::Object(request)) => Ok(request),
        Ok(_) => Err("body is not a JSON object".into()),
        Err(error) => Err(format!("invalid JSON: {error}")),
    }
}

fn describe(error: DecodeError) -> String {
    match error {
        DecodeError::Empty => "empty body".into(),
        DecodeError::Invalid(message) => message,
        DecodeError::TooLarge => "body too large".into(),
        DecodeError::Busy => "too busy to read the body".into(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes_follow_path_version_and_config() {
        assert_eq!(shape(Route::Flags, None, None), (Shape::V2, true));
        assert_eq!(shape(Route::Flags, Some("4"), None), (Shape::V2, false));
        assert_eq!(
            shape(Route::Flags, Some("2"), Some(true)),
            (Shape::V2, true)
        );
        assert_eq!(shape(Route::Flags, Some("1"), None), (Shape::Legacy, false));
        assert_eq!(shape(Route::Flags, None, Some(true)), (Shape::Legacy, true));
        assert_eq!(shape(Route::Decide, None, None), (Shape::DecideKeys, true));
        assert_eq!(shape(Route::Decide, Some("3"), None), (Shape::Legacy, true));
        assert_eq!(shape(Route::Decide, Some("4"), None), (Shape::V2, true));
    }

    #[test]
    fn v2_body_without_config() {
        let body = flags_body(Shape::V2, None);
        assert_eq!(body["flags"], json!({}));
        assert_eq!(body["errorsWhileComputingFlags"], json!(false));
        assert!(body.get("hasFeatureFlags").is_none());
    }
}
