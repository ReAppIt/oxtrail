//! Adapted from PostHog's cymbal (`rust/cymbal/src/core/stages/grouping/fingerprint.rs`, MIT,
//! Copyright (c) 2023 PostHog): earlier fingerprint formulas keep finding their issues, newest first.

use serde_json::{Map, Value};
use toasty::Executor;

use super::{ExceptionStep, Frame, exception_with, fingerprint_v2, url_path};

/// The fingerprint Oxtrail's previous formula (before native frames) gives the event, when its frames
/// are of a kind this version reads differently; `list` is the previous reading of a Sentry event.
pub(crate) fn previous(properties: &Map<String, Value>, list: Option<&Value>) -> Option<String> {
    let items = list
        .or_else(|| properties.get("$exception_list"))?
        .as_array()?;
    if list.is_none() && !items.iter().any(changed) {
        return None;
    }
    let exceptions = items
        .iter()
        .map(|item| exception_with(item, previous_frame))
        .collect::<Option<Vec<_>>>()?;
    (!exceptions.is_empty()).then(|| fingerprint_v2(&exceptions))
}

/// A raw stack with a frame whose reading changed: Apple, Java or Hermes.
fn changed(item: &Value) -> bool {
    let raw = item.pointer("/stacktrace/type").and_then(Value::as_str) != Some("resolved");
    raw && item
        .pointer("/stacktrace/frames")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .any(|frame| {
            matches!(
                frame.get("platform").and_then(Value::as_str),
                Some("apple" | "java" | "hermes")
            )
        })
}

/// A raw frame as the previous version read it.
fn previous_frame(raw: &Value) -> Frame {
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
    let function = text("function").unwrap_or_else(|| "?".to_owned());
    let platform = text("platform").unwrap_or_else(|| "custom".to_owned());
    let in_app = raw.get("in_app").and_then(Value::as_bool).unwrap_or(true);
    let resolved = |source: Option<String>, lang: &str, module: Option<String>| Frame {
        source,
        module,
        resolved_name: Some(function.clone()),
        mangled_name: function.clone(),
        lang: lang.to_owned(),
        in_app,
        resolved: true,
        ..Frame::default()
    };
    match platform.as_str() {
        "web:javascript" | "javascript" | "hermes" => {
            let filename = text("filename");
            let url_path = filename.as_deref().and_then(url_path);
            let column = raw.get("colno").and_then(Value::as_u64);
            let minified = url_path.is_some() && column.is_some_and(|column| column > 300);
            Frame {
                source: url_path,
                resolved_name: (!minified).then(|| function.clone()),
                ..resolved(None, "javascript", None)
            }
        }
        "node:javascript" => resolved(text("filename"), "javascript", text("module")),
        "java" => Frame {
            resolved_name: None,
            ..resolved(None, "java", text("module"))
        },
        "dart" => resolved(text("abs_path"), "dart", None),
        "custom" => {
            let lang = text("lang").unwrap_or_else(|| "custom".to_owned());
            let mut frame = resolved(text("filename"), &lang, text("module"));
            if raw.get("resolved").and_then(Value::as_bool) == Some(false) {
                frame.resolved_name = None;
            }
            frame
        }
        "apple" | "native" | "rust" => resolved(text("filename"), &platform, text("module")),
        other => resolved(text("filename").or_else(|| text("abs_path")), other, None),
    }
}

/// The earlier fingerprint the event's issue goes by: `None` when the current one names an issue of
/// the project, or no earlier one does.
pub async fn choose(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    step: &ExceptionStep,
) -> toasty::Result<Option<String>> {
    if step.earlier.is_empty() || known(db, project_id, &step.fingerprint).await? {
        return Ok(None);
    }
    for fingerprint in &step.earlier {
        if known(db, project_id, fingerprint).await? {
            return Ok(Some(fingerprint.clone()));
        }
    }
    Ok(None)
}

async fn known(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    fingerprint: &str,
) -> toasty::Result<bool> {
    Ok(super::store::issue_of(db, project_id, fingerprint)
        .await?
        .is_some())
}
