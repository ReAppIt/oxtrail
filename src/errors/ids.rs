//! Adapted from PostHog's cymbal (`rust/cymbal/src/core/types/langs`, MIT, Copyright (c) 2023 PostHog).

use serde_json::Value;
use sha2::{Digest, Sha512};

use super::apple::Images;
use super::hex;

/// cymbal's raw frame id of a frame as its SDK sent it, per platform, with its part (inline level).
pub(crate) fn raw_id(raw: &Value, images: &Images, part: usize) -> String {
    format!("{}/{part}", frame_id(raw, images))
}

fn frame_id(raw: &Value, images: &Images) -> String {
    let platform = raw.get("platform").and_then(Value::as_str).unwrap_or("");
    let mut hasher = Sha512::new();
    let text = |key: &str| raw.get(key).and_then(Value::as_str);
    let number = |key: &str| {
        raw.get(key)
            .and_then(Value::as_u64)
            .and_then(|value| u32::try_from(value).ok())
    };
    let be = |key: &str| number(key).unwrap_or_default().to_be_bytes();
    let context = |hasher: &mut Sha512| {
        for side in ["pre_context", "post_context"] {
            for line in raw
                .get(side)
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
            {
                hasher.update(line.as_str().unwrap_or_default().as_bytes());
            }
        }
    };
    match platform {
        "node:javascript" | "python" => {
            text("context_line").inspect(|line| hasher.update(line.as_bytes()));
            hasher.update(text("filename").unwrap_or_default().as_bytes());
            hasher.update(text("function").unwrap_or_default().as_bytes());
            hasher.update(be("lineno"));
            if platform == "node:javascript" {
                hasher.update(be("colno"));
            }
            text("module").inspect(|module| hasher.update(module.as_bytes()));
            context(&mut hasher);
        }
        "ruby" => {
            text("context_line").inspect(|line| hasher.update(line.as_bytes()));
            hasher.update(text("filename").unwrap_or_default().as_bytes());
            hasher.update(text("function").unwrap_or_default().as_bytes());
            hasher.update(be("lineno"));
            context(&mut hasher);
        }
        "go" => {
            hasher.update(text("filename").unwrap_or_default().as_bytes());
            hasher.update(text("function").unwrap_or_default().as_bytes());
            hasher.update(be("lineno"));
        }
        "php" => {
            for key in ["context_line", "filename", "function"] {
                text(key).inspect(|value| hasher.update(value.as_bytes()));
            }
            hasher.update(be("lineno"));
            context(&mut hasher);
        }
        "dart" => {
            for key in ["filename", "package"] {
                text(key).inspect(|value| hasher.update(value.as_bytes()));
            }
            hasher.update(text("function").unwrap_or_default().as_bytes());
            hasher.update(be("lineno"));
            hasher.update(be("colno"));
        }
        "custom" => {
            for key in ["context_line", "filename"] {
                text(key).inspect(|value| hasher.update(value.as_bytes()));
            }
            hasher.update(text("function").unwrap_or_default().as_bytes());
            hasher.update(be("lineno"));
            hasher.update(be("colno"));
            hasher.update(text("lang").unwrap_or_default().as_bytes());
            let resolved = raw.get("resolved").and_then(Value::as_bool) == Some(true);
            hasher.update(resolved.to_string().as_bytes());
            text("module").inspect(|module| hasher.update(module.as_bytes()));
            context(&mut hasher);
        }
        "hermes" => {
            hasher.update(text("function").unwrap_or_default().as_bytes());
            hasher.update(text("filename").unwrap_or_default().as_bytes());
            if let Some(column) = number("colno") {
                hasher.update(column.to_string().as_bytes());
            }
            text("chunk_id")
                .or_else(|| text("chunkId"))
                .inspect(|id| hasher.update(id.as_bytes()));
        }
        "java" => return java(raw),
        "apple" | "native" | "rust" => {
            match images.relative(raw) {
                Some((image, relative)) => {
                    hasher.update(image.debug_id.as_bytes());
                    hasher.update(format!("rel:0x{relative:x}").as_bytes());
                }
                None => {
                    text("instruction_addr").inspect(|addr| hasher.update(addr.as_bytes()));
                }
            }
            if platform == "apple" {
                for key in ["module", "function", "image_uuid"] {
                    text(key).inspect(|value| hasher.update(value.as_bytes()));
                }
            } else {
                for key in ["function", "filename"] {
                    text(key).inspect(|value| hasher.update(value.as_bytes()));
                }
                hasher.update(be("lineno"));
                hasher.update(be("colno"));
                text("module").inspect(|module| hasher.update(module.as_bytes()));
                if raw.get("inline").and_then(Value::as_bool) == Some(true) {
                    hasher.update(b"inline");
                }
                if text("lang") == Some("dart") {
                    hasher.update(b"dart-exact-pc");
                }
                hasher.update(b"native");
            }
        }
        _ => {
            hasher.update(text("function").unwrap_or("?").as_bytes());
            if let (Some(line), Some(column)) = (
                raw.get("lineno").and_then(Value::as_u64),
                raw.get("colno").and_then(Value::as_u64),
            ) {
                hasher.update(line.to_string().as_bytes());
                hasher.update(column.to_string().as_bytes());
            }
            hasher.update(text("filename").unwrap_or_default().as_bytes());
        }
    }
    hex(&hasher.finalize())
}

/// cymbal's `java-v2` id: every field length-prefixed, every optional one with a presence byte.
fn java(raw: &Value) -> String {
    let text = |key: &str| raw.get(key).and_then(Value::as_str);
    let mut hasher = Sha512::new();
    optional(&mut hasher, text("filename"));
    prefixed(&mut hasher, text("function").unwrap_or_default().as_bytes());
    match raw.get("lineno").and_then(Value::as_u64) {
        Some(line) => {
            hasher.update([1u8]);
            hasher.update(line.to_be_bytes());
        }
        None => hasher.update([0u8]),
    }
    prefixed(&mut hasher, text("module").unwrap_or_default().as_bytes());
    optional(&mut hasher, text("map_id"));
    let lines = |key: &str| -> Vec<&str> {
        raw.get(key)
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .map(|line| line.as_str().unwrap_or_default())
            .collect()
    };
    let (pre, post) = (lines("pre_context"), lines("post_context"));
    if text("context_line").is_some() || !pre.is_empty() || !post.is_empty() {
        optional(&mut hasher, text("context_line"));
        for (side, lines) in [(0u8, &pre), (1u8, &post)] {
            hasher.update([side]);
            hasher.update((lines.len() as u64).to_be_bytes());
            for line in lines {
                prefixed(&mut hasher, line.as_bytes());
            }
        }
    }
    format!("java-v2:{}", hex(&hasher.finalize()))
}

fn prefixed(hasher: &mut Sha512, value: &[u8]) {
    hasher.update((value.len() as u64).to_be_bytes());
    hasher.update(value);
}

fn optional(hasher: &mut Sha512, value: Option<&str>) {
    match value {
        Some(value) => {
            hasher.update([1u8]);
            prefixed(hasher, value.as_bytes());
        }
        None => hasher.update([0u8]),
    }
}

#[cfg(test)]
mod tests {
    use serde_json::{Map, json};

    use super::*;

    fn images(value: serde_json::Value) -> Images {
        let mut properties = Map::new();
        properties.insert("$debug_images".into(), value);
        Images::read(&properties)
    }

    fn sha(parts: &[&[u8]]) -> String {
        let mut hasher = Sha512::new();
        for part in parts {
            hasher.update(part);
        }
        hex(&hasher.finalize())
    }

    #[test]
    fn javascript_ids_hash_the_function_position_and_file() {
        let frame = json!({ "platform": "web:javascript", "function": "f", "lineno": 3, "colno": 9, "filename": "a.js" });
        assert_eq!(
            raw_id(&frame, &Images::default(), 0),
            format!("{}/0", sha(&[b"f", b"3", b"9", b"a.js"]))
        );
        let no_column = json!({ "platform": "web:javascript", "lineno": 3, "filename": "a.js" });
        assert_eq!(
            raw_id(&no_column, &Images::default(), 2),
            format!("{}/2", sha(&[b"?", b"a.js"]))
        );
    }

    /// An Apple frame's id survives ASLR: the image's debug id and the address relative to it.
    #[test]
    fn apple_ids_are_relative_to_their_image() {
        let at = |image: &str, instruction: &str| {
            json!({ "platform": "apple", "module": "shop-runner",
            "function": "main", "image_addr": image, "instruction_addr": instruction })
        };
        let images = |image: &str| {
            images(json!([{ "debug_id": "7919FB80", "image_addr": image, "image_size": 4096 }]))
        };
        let first = raw_id(&at("0x1000", "0x1010"), &images("0x1000"), 0);
        assert_eq!(
            first,
            format!(
                "{}/0",
                sha(&[b"7919FB80", b"rel:0x10", b"shop-runner", b"main"])
            )
        );
        assert_eq!(raw_id(&at("0x9000", "0x9010"), &images("0x9000"), 0), first);
        let unknown = raw_id(&at("0x9000", "0x9010"), &Images::default(), 1);
        assert_eq!(
            unknown,
            format!("{}/1", sha(&[b"0x9010", b"shop-runner", b"main"]))
        );
    }

    #[test]
    fn java_ids_are_length_prefixed() {
        let frame = json!({ "platform": "java", "filename": "Shop.kt", "function": "checkOut", "lineno": 97, "module": "com.shop" });
        let id = raw_id(&frame, &Images::default(), 0);
        let mut hasher = Sha512::new();
        hasher.update([1u8]);
        hasher.update(7u64.to_be_bytes());
        hasher.update(b"Shop.kt");
        hasher.update(8u64.to_be_bytes());
        hasher.update(b"checkOut");
        hasher.update([1u8]);
        hasher.update(97u64.to_be_bytes());
        hasher.update(8u64.to_be_bytes());
        hasher.update(b"com.shop");
        hasher.update([0u8]);
        assert_eq!(id, format!("java-v2:{}/0", hex(&hasher.finalize())));
    }

    #[test]
    fn hermes_and_dart_ids_hash_their_own_fields() {
        let hermes = json!({ "platform": "hermes", "function": "f", "filename": "app.bundle", "colno": 12, "chunk_id": "c" });
        assert_eq!(
            raw_id(&hermes, &Images::default(), 0),
            format!("{}/0", sha(&[b"f", b"app.bundle", b"12", b"c"]))
        );
        let dart = json!({ "platform": "dart", "filename": "shop.dart", "package": "shop", "function": "f", "lineno": 2, "colno": 3 });
        assert_eq!(
            raw_id(&dart, &Images::default(), 0),
            format!(
                "{}/0",
                sha(&[
                    b"shop.dart",
                    b"shop",
                    b"f",
                    &2u32.to_be_bytes(),
                    &3u32.to_be_bytes()
                ])
            )
        );
    }
}
