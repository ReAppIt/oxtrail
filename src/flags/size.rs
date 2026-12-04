//! What JSON costs in memory once parsed: of a built `Value`, and of a text counted before it is built.

use std::fmt;

use serde::Deserialize;
use serde::de::{Deserializer, MapAccess, SeqAccess, Visitor};
use serde_json::Value;

const VALUE: usize = size_of::<Value>();
const STRING: usize = size_of::<String>();
/// A map entry: its key and value, in B-tree nodes that may be half empty.
const ENTRY: usize = 2 * (STRING + VALUE);

/// Bytes `value` holds on the heap, beyond its own size.
pub fn heap(value: &Value) -> usize {
    match value {
        Value::String(text) => text.capacity(),
        Value::Array(values) => values.capacity() * VALUE + values.iter().map(heap).sum::<usize>(),
        Value::Object(map) => map
            .iter()
            .map(|(key, value)| ENTRY + key.capacity() + heap(value))
            .sum(),
        _ => 0,
    }
}

/// Bytes `text` takes while serde_json parses it into a `Value`, counted without building it.
pub fn parsed(text: &str) -> serde_json::Result<usize> {
    let mut deserializer = serde_json::Deserializer::from_str(text);
    let Size(size) = Size::deserialize(&mut deserializer)?;
    deserializer.end()?;
    Ok(VALUE + size)
}

/// Heap bytes of one value; an array counts the buffer it had grown out of as well.
struct Size(usize);

impl<'de> Deserialize<'de> for Size {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        deserializer.deserialize_any(Counter)
    }
}

struct Counter;

impl<'de> Visitor<'de> for Counter {
    type Value = Size;

    fn expecting(&self, formatter: &mut fmt::Formatter) -> fmt::Result {
        formatter.write_str("any JSON value")
    }

    fn visit_bool<E>(self, _: bool) -> Result<Size, E> {
        Ok(Size(0))
    }

    fn visit_i64<E>(self, _: i64) -> Result<Size, E> {
        Ok(Size(0))
    }

    fn visit_u64<E>(self, _: u64) -> Result<Size, E> {
        Ok(Size(0))
    }

    fn visit_f64<E>(self, _: f64) -> Result<Size, E> {
        Ok(Size(0))
    }

    fn visit_unit<E>(self) -> Result<Size, E> {
        Ok(Size(0))
    }

    fn visit_none<E>(self) -> Result<Size, E> {
        Ok(Size(0))
    }

    fn visit_str<E>(self, text: &str) -> Result<Size, E> {
        Ok(Size(text.len()))
    }

    fn visit_seq<A: SeqAccess<'de>>(self, mut seq: A) -> Result<Size, A::Error> {
        let (mut count, mut total) = (0usize, 0usize);
        while let Some(Size(size)) = seq.next_element()? {
            count += 1;
            total = total.saturating_add(size);
        }
        let capacity = if count == 0 {
            0
        } else {
            count.next_power_of_two().max(4)
        };
        Ok(Size(
            total.saturating_add((capacity + capacity / 2) * VALUE),
        ))
    }

    fn visit_map<A: MapAccess<'de>>(self, mut map: A) -> Result<Size, A::Error> {
        let mut total = 0usize;
        while let Some(Size(key)) = map.next_key()? {
            let Size(value) = map.next_value()?;
            total = total.saturating_add(ENTRY + key + value);
        }
        Ok(Size(total))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_text_counts_at_least_what_its_value_holds() {
        for text in [
            r#"{"person_properties": {"k0": [0, 0, 0, 0, 0, 0, 0, 0, 0]}}"#,
            r#"{"a": "text", "b": [1, "two", {"c": null}], "d": true}"#,
            r#"[[], [[]], {}]"#,
            r#""éscaped""#,
        ] {
            let value: Value = serde_json::from_str(text).unwrap();
            let counted = parsed(text).unwrap();
            assert!(counted >= VALUE + heap(&value), "{text}: {counted}");
        }
        assert!(parsed("{").is_err());
        assert!(parsed("1 2").is_err());
    }

    #[test]
    fn an_array_of_numbers_counts_a_value_per_element_and_its_growth() {
        let text = format!("[{}0]", "0,".repeat(1023));
        assert_eq!(parsed(&text).unwrap(), VALUE + 1536 * VALUE);
    }
}
