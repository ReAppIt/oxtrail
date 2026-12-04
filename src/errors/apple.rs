//! Adapted from PostHog's cymbal (`rust/cymbal/src/core/types/langs/{apple,native}.rs`, MIT,
//! Copyright (c) 2023 PostHog): Apple frames, their debug images and their failure frames.

use serde_json::{Map, Value};

use super::Frame;

/// `$debug_images` entries read from one event.
pub const MAX_IMAGES: usize = 1_000;

/// cymbal's `APPLE_SYSTEM_MODULES`, matched as prefixes, and `dyld`, which Sentry names without a path.
const SYSTEM_MODULES: &[&str] = &[
    "Foundation",
    "UIKit",
    "CoreFoundation",
    "SwiftUI",
    "Combine",
    "CoreGraphics",
    "QuartzCore",
    "Security",
    "CFNetwork",
    "CoreData",
    "CoreLocation",
    "AVFoundation",
    "Metal",
    "MetalKit",
    "AppKit",
    "WebKit",
    "IOKit",
    "GraphicsServices",
    "UpdateCycle",
    "UIKitCore",
    "UIKitServices",
    "UIFoundation",
    "FrontBoardServices",
    "BackBoardServices",
    "SpringBoardServices",
    "BaseBoard",
    "AttributeGraph",
    "SwiftUICore",
    "libsystem_",
    "libdispatch",
    "libswift",
    "libobjc",
    "libxpc",
    "libdyld",
    "dyld",
];

/// One `$debug_images` entry.
#[derive(Debug, Clone)]
pub struct Image {
    pub debug_id: String,
    pub image_addr: u64,
    pub image_size: Option<u64>,
}

/// An event's debug images, in the order sent.
#[derive(Debug, Clone, Default)]
pub struct Images(pub Vec<Image>);

impl Images {
    /// The first [`MAX_IMAGES`] of `$debug_images` with a debug id and an image address.
    pub fn read(properties: &Map<String, Value>) -> Self {
        let images = properties
            .get("$debug_images")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
            .take(MAX_IMAGES)
            .filter_map(|image| {
                Some(Image {
                    debug_id: image.get("debug_id")?.as_str()?.to_owned(),
                    image_addr: address(image.get("image_addr")?.as_str()?)?,
                    image_size: image.get("image_size").and_then(Value::as_u64),
                })
            })
            .collect();
        Self(images)
    }

    /// cymbal's `find_debug_image`: the image at the frame's `image_addr`, else the one its address is in.
    pub fn find(&self, instruction: u64, frame_image: Option<u64>) -> Option<&Image> {
        self.0.iter().find(|image| {
            frame_image == Some(image.image_addr)
                || image.image_size.is_some_and(|size| {
                    instruction >= image.image_addr
                        && instruction < image.image_addr.saturating_add(size)
                })
        })
    }

    /// The frame's image and its address relative to it, as cymbal's `launch_invariant_addr`.
    pub fn relative<'a>(&'a self, raw: &Value) -> Option<(&'a Image, u64)> {
        let instruction = address(raw.get("instruction_addr")?.as_str()?)?;
        let frame_image = raw
            .get("image_addr")
            .and_then(Value::as_str)
            .and_then(address);
        let image = self.find(instruction, frame_image)?;
        Some((image, instruction.checked_sub(image.image_addr)?))
    }
}

/// A hexadecimal address, with or without `0x`.
pub fn address(text: &str) -> Option<u64> {
    let text = text.trim();
    let digits = text
        .strip_prefix("0x")
        .or_else(|| text.strip_prefix("0X"))
        .unwrap_or(text);
    u64::from_str_radix(digits, 16).ok()
}

fn system_module(module: Option<&str>) -> bool {
    module.is_some_and(|module| {
        SYSTEM_MODULES
            .iter()
            .any(|prefix| module.starts_with(prefix))
    })
}

/// An Apple frame of Apple's own code: its image is a system path or its module a system module.
pub fn is_system(raw: &Value) -> bool {
    let package = raw
        .get("package")
        .and_then(Value::as_str)
        .unwrap_or_default();
    package.contains("/System/Library/")
        || package.contains("/usr/lib/")
        || system_module(raw.get("module").and_then(Value::as_str))
}

/// cymbal's `resolved_in_app`: the client's flag, unless a system module or generated code.
pub fn in_app(client: bool, module: Option<&str>, source: Option<&str>) -> bool {
    client && !system_module(module) && source != Some("<compiler-generated>")
}

/// cymbal's `lang_from_filename`, Swift by default.
pub fn lang(filename: Option<&str>) -> &'static str {
    match filename.and_then(|file| file.rsplit('.').next()) {
        Some("kt" | "kts") => "kotlin",
        Some("m") => "objectivec",
        Some("mm") => "objectivecpp",
        Some("c" | "h") => "c",
        Some("cpp" | "cc" | "cxx") => "cpp",
        _ => "swift",
    }
}

/// cymbal's failure frame of an Apple frame no symbol set resolved (the function is not demangled).
pub fn failure(raw: &Value, reason: Option<String>) -> Frame {
    let text = |key: &str| raw.get(key).and_then(Value::as_str).map(str::to_owned);
    let function = text("function").filter(|function| !function.is_empty());
    let module = text("module");
    let filename = text("filename");
    let source = filename
        .clone()
        .or_else(|| match (&module, text("image_addr")) {
            (Some(module), Some(addr)) => Some(format!("{module} +{addr}")),
            (Some(module), None) => Some(module.clone()),
            _ => None,
        });
    let client = raw.get("in_app").and_then(Value::as_bool).unwrap_or(true);
    Frame {
        in_app: in_app(client, module.as_deref(), filename.as_deref()),
        source,
        module,
        mangled_name: function.clone().unwrap_or_default(),
        resolved_name: function,
        lang: lang(filename.as_deref()).to_owned(),
        line: raw.get("lineno").and_then(Value::as_u64),
        column: raw.get("colno").and_then(Value::as_u64),
        resolved: false,
        resolve_failure: reason,
        system: is_system(raw),
        ..Frame::default()
    }
}

/// Image paths of sentry-cocoa's own frameworks, as its `SentryFrameRemover` matches them.
fn sentry_image(package: &str) -> bool {
    let package = package.to_lowercase();
    [
        "/sentry.framework/",
        "/sentryprivate.framework/",
        "/sentryobjc.framework/",
    ]
    .iter()
    .any(|path| package.contains(path))
        || package.ends_with("/sentryobjc.dylib")
}

fn sentry_name(name: &str) -> bool {
    let name = name.trim_start_matches('_');
    ["Sentry", "-[Sentry", "+[Sentry", "$s6Sentry", "s6Sentry"]
        .iter()
        .any(|prefix| name.starts_with(prefix))
}

/// Whether a frame of a `sentry.cocoa` event is Sentry's own, by its image or its function's name.
fn is_sentry(frame: &Value) -> bool {
    let raw = frame.pointer("/junk_drawer/raw_frame").unwrap_or(frame);
    let text = |value: &Value, key: &str| value.get(key).and_then(Value::as_str).map(str::to_owned);
    text(raw, "package").is_some_and(|package| sentry_image(&package))
        || [
            text(frame, "resolved_name"),
            text(frame, "mangled_name"),
            text(raw, "function"),
        ]
        .into_iter()
        .flatten()
        .any(|name| sentry_name(&name))
}

/// Drops the innermost frames of each stack while they are Sentry's own (§2 (c) of the errors contract).
pub fn cut_sentry_frames(properties: &mut Map<String, Value>) {
    let items = properties
        .get_mut("$exception_list")
        .and_then(Value::as_array_mut)
        .into_iter()
        .flatten();
    for item in items {
        if let Some(frames) = item
            .pointer_mut("/stacktrace/frames")
            .and_then(Value::as_array_mut)
        {
            while frames.last().is_some_and(is_sentry) {
                frames.pop();
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use serde_json::json;

    use super::*;

    #[test]
    fn an_image_is_found_by_its_address_then_by_its_range() {
        let mut properties = Map::new();
        properties.insert(
            "$debug_images".into(),
            json!([{ "debug_id": "A", "image_addr": "0x1000", "image_size": 256 },
                { "debug_id": "B", "image_addr": "0x2000" },
                { "debug_id": "C" }]),
        );
        let images = Images::read(&properties);
        assert_eq!(images.0.len(), 2);
        assert_eq!(images.find(0x10ff, None).unwrap().debug_id, "A");
        assert!(images.find(0x1100, None).is_none());
        assert_eq!(images.find(0x2100, Some(0x2000)).unwrap().debug_id, "B");
        assert!(images.find(0x2100, None).is_none(), "B has no size");
        let frame = json!({ "instruction_addr": "0x1010" });
        assert_eq!(
            images
                .relative(&frame)
                .map(|(image, at)| (image.debug_id.as_str(), at)),
            Some(("A", 0x10))
        );
        assert_eq!(address("0X1F"), Some(31));
        assert_eq!(address("zz"), None);
    }

    #[test]
    fn apples_code_is_system_and_never_in_app() {
        assert!(is_system(&json!({ "package": "/usr/lib/dyld" })));
        assert!(is_system(
            &json!({ "package": "/System/Library/Frameworks/UIKit.framework/UIKit" })
        ));
        assert!(is_system(&json!({ "module": "libsystem_kernel.dylib" })));
        assert!(!is_system(
            &json!({ "module": "shop-runner", "package": "/private/tmp/shop-runner" })
        ));
        assert!(!in_app(true, Some("UIKitCore"), None));
        assert!(!in_app(true, Some("Shop"), Some("<compiler-generated>")));
        assert!(in_app(true, Some("Shop"), Some("Shop.swift")));
        assert_eq!(
            (lang(Some("a.m")), lang(Some("a.kt")), lang(None)),
            ("objectivec", "kotlin", "swift")
        );
    }

    #[test]
    fn sentrys_own_innermost_frames_are_cut() {
        let app = json!({ "platform": "apple", "function": "main" });
        let by_image =
            json!({ "platform": "apple", "package": "/app/Frameworks/Sentry.framework/Sentry" });
        let by_name =
            json!({ "platform": "apple", "function": "-[SentryClient captureError:withScope:]" });
        let resolved = json!({ "resolved_name": "SentrySDK.capture(error:)", "junk_drawer": { "raw_frame": { "package": "/app/shop" } } });
        let mut properties = Map::new();
        properties.insert(
            "$exception_list".into(),
            json!([{ "stacktrace": { "frames": [app, by_name, app, by_image, by_name, resolved] } },
                { "stacktrace": { "frames": [by_name] } }]),
        );
        cut_sentry_frames(&mut properties);
        assert_eq!(
            properties["$exception_list"][0]["stacktrace"]["frames"],
            json!([app, by_name, app])
        );
        assert_eq!(
            properties["$exception_list"][1]["stacktrace"]["frames"],
            json!([])
        );
    }
}
