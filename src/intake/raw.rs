//! A decoded body read without building it: its events walked one at a time, and the fields that
//! are checked before any per-event work (the token first).

use std::fmt;
use std::ops::Range;

use serde::Deserialize;
use serde::de::{Deserializer, Error as _, SeqAccess, Visitor};
use serde_json::value::RawValue;
use serde_json::{Map, Value};

/// Where a body's events are, and what its wrapper says about them.
#[derive(Debug, Default)]
pub struct Split {
    /// The JSON array of events, or the one event, as a range of the text.
    pub events: Range<usize>,
    /// The body is one event object, not an array.
    pub single: bool,
    /// The `api_key` or `token` of a `{"batch": [...]}` wrapper.
    pub token: Option<String>,
    /// The wrapper's `sent_at`.
    pub sent_at: Option<String>,
}

impl Split {
    /// Calls `f` with each event's JSON, in order, stopping at its first error.
    pub fn each<E>(&self, text: &str, mut f: impl FnMut(&str) -> Result<(), E>) -> Result<(), E> {
        let events = &text[self.events.clone()];
        if self.single {
            return f(events);
        }
        match each(events, |item| f(item.get())) {
            Ok(()) => Ok(()),
            Err(Stopped::By(error)) => Err(error),
            Err(Stopped::Json(message)) => unreachable!("checked by split: {message}"),
        }
    }
}

/// Why [`each`] stopped.
#[derive(Debug)]
pub enum Stopped<E> {
    /// The text isn't a JSON array.
    Json(String),
    By(E),
}

/// Calls `f` with each item of the JSON array `array`, without collecting them.
pub fn each<'a, E>(
    array: &'a str,
    f: impl FnMut(&'a RawValue) -> Result<(), E>,
) -> Result<(), Stopped<E>> {
    struct Items<'f, F, E> {
        f: &'f mut F,
        stopped: &'f mut Option<E>,
    }
    impl<'de, F: FnMut(&'de RawValue) -> Result<(), E>, E> Visitor<'de> for Items<'_, F, E> {
        type Value = ();

        fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
            formatter.write_str("an array")
        }

        fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<(), A::Error> {
            while let Some(item) = seq.next_element::<&'de RawValue>()? {
                if let Err(error) = (self.f)(item) {
                    *self.stopped = Some(error);
                    return Err(A::Error::custom("stopped"));
                }
            }
            Ok(())
        }
    }
    let mut f = f;
    let mut stopped = None;
    let mut deserializer = serde_json::Deserializer::from_str(array);
    let result = deserializer
        .deserialize_seq(Items {
            f: &mut f,
            stopped: &mut stopped,
        })
        .and_then(|()| deserializer.end());
    match (stopped, result) {
        (Some(error), _) => Err(Stopped::By(error)),
        (None, Err(error)) => Err(Stopped::Json(error.to_string())),
        (None, Ok(())) => Ok(()),
    }
}

/// Wrapper fields; `batch` stays raw, as it may be anything.
#[derive(Deserialize)]
struct Wrapper<'a> {
    #[serde(borrow, default)]
    api_key: Option<&'a RawValue>,
    #[serde(borrow, default)]
    token: Option<&'a RawValue>,
    #[serde(borrow, default)]
    batch: Option<&'a RawValue>,
    #[serde(borrow, default)]
    sent_at: Option<&'a RawValue>,
}

/// An array of event objects, one event object or, when `wrappers`, a `{"api_key"|"token", "batch"}`
/// wrapper. Errors are the message of a 400.
pub fn split(text: &str, wrappers: bool) -> Result<Split, String> {
    let trimmed = text.trim_start();
    match trimmed.as_bytes().first() {
        Some(b'[') => Ok(Split {
            events: objects(text, trimmed)?,
            ..Split::default()
        }),
        Some(b'{') => {
            if wrappers {
                let wrapper: Wrapper =
                    serde_json::from_str(text).map_err(|error| error.to_string())?;
                let token = string(wrapper.api_key).or_else(|| string(wrapper.token));
                if let (Some(token), Some(batch)) = (&token, wrapper.batch)
                    && batch.get().starts_with('[')
                {
                    return Ok(Split {
                        events: objects(text, batch.get())?,
                        single: false,
                        token: Some(token.clone()),
                        sent_at: string(wrapper.sent_at),
                    });
                }
            }
            let whole: &RawValue = serde_json::from_str(text).map_err(|error| error.to_string())?;
            Ok(Split {
                events: range_in(text, whole.get()),
                single: true,
                ..Split::default()
            })
        }
        _ => {
            serde_json::from_str::<serde::de::IgnoredAny>(text)
                .map_err(|error| error.to_string())?;
            Err("payload is not an object or array".into())
        }
    }
}

/// `array`, a slice of `text`, once checked to hold only objects.
fn objects(text: &str, array: &str) -> Result<Range<usize>, String> {
    let checked = each(array, |item| match item.get().starts_with('{') {
        true => Ok(()),
        false => Err("an event is not an object".to_owned()),
    });
    match checked {
        Ok(()) => Ok(range_in(text, array.trim_end())),
        Err(Stopped::Json(message) | Stopped::By(message)) => Err(message),
    }
}

/// Where `part`, a slice of `text`, lies in it.
pub fn range_in(text: &str, part: &str) -> Range<usize> {
    let start = part.as_ptr() as usize - text.as_ptr() as usize;
    start..start + part.len()
}

/// The string `raw` holds, when it is a non-empty JSON string.
pub fn string(raw: Option<&RawValue>) -> Option<String> {
    any_string(raw).filter(|text| !text.is_empty())
}

/// The string `raw` holds, empty or not, when it is a JSON string.
pub fn any_string(raw: Option<&RawValue>) -> Option<String> {
    raw.filter(|raw| raw.get().starts_with('"'))
        .and_then(|raw| serde_json::from_str::<String>(raw.get()).ok())
}

/// For `#[serde(deserialize_with)]` on an `Option<&RawValue>`: `null` is `Some`, only absence is `None`.
pub fn present<'de, D: serde::Deserializer<'de>>(
    deserializer: D,
) -> Result<Option<&'de RawValue>, D::Error> {
    <&RawValue>::deserialize(deserializer).map(Some)
}

#[derive(Deserialize)]
struct TokenFields<'a> {
    #[serde(borrow, default)]
    event: Option<&'a RawValue>,
    #[serde(borrow, default)]
    token: Option<&'a RawValue>,
    #[serde(borrow, default, rename = "$token")]
    dollar_token: Option<&'a RawValue>,
    #[serde(borrow, default)]
    api_key: Option<&'a RawValue>,
    #[serde(borrow, default)]
    properties: Option<&'a RawValue>,
}

#[derive(Deserialize)]
struct PropertiesToken<'a> {
    #[serde(borrow, default)]
    token: Option<&'a RawValue>,
}

/// An event's name and token: its own `token`, `$token` or `api_key`, else `properties.token`.
pub fn name_and_token(event: &str) -> (Option<String>, Option<String>) {
    match serde_json::from_str::<TokenFields>(event) {
        Ok(fields) => {
            let token = string(fields.token)
                .or_else(|| string(fields.dollar_token))
                .or_else(|| string(fields.api_key))
                .or_else(|| {
                    let properties = fields.properties?;
                    let token = serde_json::from_str::<PropertiesToken>(properties.get()).ok()?;
                    string(token.token)
                });
            (string(fields.event), token)
        }
        // Repeated keys, which the derived reader refuses: read it whole, as the event will be.
        Err(_) if event.len() <= super::MAX_EVENT_BYTES => {
            let object: Map<String, Value> = serde_json::from_str(event).unwrap_or_default();
            let text = |object: &Map<String, Value>, key: &str| match object.get(key) {
                Some(Value::String(text)) if !text.is_empty() => Some(text.clone()),
                _ => None,
            };
            let token = ["token", "$token", "api_key"]
                .iter()
                .find_map(|key| text(&object, key))
                .or_else(|| match object.get("properties") {
                    Some(Value::Object(properties)) => text(properties, "token"),
                    _ => None,
                });
            (text(&object, "event"), token)
        }
        Err(_) => (None, None),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn shapes() {
        let events = |text: &str, split: &Split| {
            let mut events = Vec::new();
            split
                .each(text, |event| {
                    events.push(event.to_owned());
                    Ok::<_, ()>(())
                })
                .unwrap();
            events
        };
        let text = r#"  [{"event":"a"}, {"event":"b","token":"t"}]"#;
        let split = split(text, true).unwrap();
        assert_eq!(
            events(text, &split),
            [r#"{"event":"a"}"#, r#"{"event":"b","token":"t"}"#]
        );
        assert!(!split.single);

        let text = r#"{"api_key":"k","batch":[{"event":"a"}],"sent_at":"2026-12-01T10:00:00Z"}"#;
        let split = super::split(text, true).unwrap();
        assert_eq!(split.token.as_deref(), Some("k"));
        assert_eq!(events(text, &split), [r#"{"event":"a"}"#]);
        assert_eq!(split.sent_at.as_deref(), Some("2026-12-01T10:00:00Z"));
        // Without wrappers (recordings), or without a token, it's one event.
        assert!(super::split(text, false).unwrap().single);
        assert!(super::split(r#"{"batch":[]}"#, true).unwrap().single);

        assert_eq!(
            super::split("[1]", true).unwrap_err(),
            "an event is not an object"
        );
        assert_eq!(
            super::split("\"x\"", true).unwrap_err(),
            "payload is not an object or array"
        );
        assert!(super::split("[{", true).is_err());
    }

    #[test]
    fn tokens() {
        assert_eq!(
            name_and_token(r#"{"event":"x","properties":{"token":"p"}}"#),
            (Some("x".into()), Some("p".into()))
        );
        assert_eq!(
            name_and_token(r#"{"$token":"d","api_key":"k"}"#)
                .1
                .as_deref(),
            Some("d")
        );
        assert_eq!(name_and_token(r#"{"token":""}"#).1, None);
        assert_eq!(
            name_and_token(r#"{"token":"a","token":"b"}"#).1.as_deref(),
            Some("b")
        );
    }
}
