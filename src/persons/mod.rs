//! Adapted from PostHog's `nodejs/src/ingestion/common/persons` and `common/utils` (MIT), see THIRD_PARTY_NOTICES.md.
//! What each event asks of persons, worked out at intake; [`store`] applies it in the writer.

pub mod store;

use serde::{Deserialize, Serialize};
use serde_json::{Map, Value};

/// What an event asks of persons.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub enum PersonStep {
    /// Stored without a person (`$process_person_profile: false`).
    Personless,
    /// Not stored: a person-only event sent with person processing off.
    Drop,
    /// Creates or updates the distinct ID's person.
    Process(PersonOps),
}

/// The person changes one event states, before looking at the person.
#[derive(Debug, Clone, PartialEq, Default, Serialize, Deserialize)]
pub struct PersonOps {
    pub set: Map<String, Value>,
    /// `$set_once` keys that `$set` doesn't also name.
    pub set_once: Map<String, Value>,
    pub unset: Vec<String>,
    /// `$exception` and `$$heatmap` never change person properties.
    pub denied: bool,
    /// Person events write every change, frequently-changing properties included.
    pub force: bool,
    pub merge: Option<Merge>,
}

/// The other distinct ID an `$identify`, `$create_alias` or `$merge_dangerously` names.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Merge {
    pub other_distinct_id: String,
    /// `$merge_dangerously` also merges a person who is already identified.
    pub dangerously: bool,
}

const PERSON_ONLY_EVENTS: [&str; 4] = [
    "$identify",
    "$create_alias",
    "$merge_dangerously",
    "$groupidentify",
];
const PERSON_EVENTS: [&str; 4] = ["$identify", "$create_alias", "$merge_dangerously", "$set"];
const NO_PERSON_UPDATE_EVENTS: [&str; 2] = ["$exception", "$$heatmap"];

/// Event properties copied to the person as `$set`, and as `$initial_*` in `$set_once`.
const EVENT_TO_PERSON_PROPERTIES: [&str; 46] = [
    "$app_build",
    "$app_name",
    "$app_namespace",
    "$app_version",
    "$browser",
    "$browser_version",
    "$device_type",
    "$current_url",
    "$pathname",
    "$os",
    "$os_name",
    "$os_version",
    "$referring_domain",
    "$referrer",
    "$screen_height",
    "$screen_width",
    "$viewport_height",
    "$viewport_width",
    "$raw_user_agent",
    "utm_source",
    "utm_medium",
    "utm_campaign",
    "utm_content",
    "utm_name",
    "utm_term",
    "gclid",
    "gad_source",
    "gclsrc",
    "dclid",
    "gbraid",
    "wbraid",
    "fbclid",
    "msclkid",
    "twclid",
    "li_fat_id",
    "mc_cid",
    "igshid",
    "ttclid",
    "rdt_cid",
    "irclid",
    "_kx",
    "epik",
    "qclid",
    "sccid",
    "oppref",
    "bfcid",
];

/// Properties whose change alone doesn't rewrite the person, unless the event is a person event.
const FILTERED_UPDATE_PROPERTIES: [&str; 31] = [
    "$current_url",
    "$pathname",
    "$referring_domain",
    "$referrer",
    "$screen_height",
    "$screen_width",
    "$viewport_height",
    "$viewport_width",
    "$browser",
    "$browser_version",
    "$device_type",
    "$raw_user_agent",
    "$os",
    "$os_name",
    "$os_version",
    "$geoip_postal_code",
    "$geoip_time_zone",
    "$geoip_latitude",
    "$geoip_longitude",
    "$geoip_accuracy_radius",
    "$geoip_subdivision_1_code",
    "$geoip_subdivision_1_name",
    "$geoip_subdivision_2_code",
    "$geoip_subdivision_2_name",
    "$geoip_subdivision_3_code",
    "$geoip_subdivision_3_name",
    "$geoip_city_confidence",
    "$geoip_country_confidence",
    "$geoip_postal_code_confidence",
    "$geoip_subdivision_1_confidence",
    "$geoip_subdivision_2_confidence",
];

/// Rewrites `properties` as PostHog's ingestion does and says what the event asks of persons.
pub fn prepare(event: &str, properties: &mut Map<String, Value>) -> PersonStep {
    if event != "$snapshot" && event != "$performance_event" {
        normalize_os_alias(properties);
        lift_person_properties(properties);
    }
    if properties.get("$process_person_profile") == Some(&Value::Bool(false)) {
        if PERSON_ONLY_EVENTS.contains(&event) {
            return PersonStep::Drop;
        }
        strip_person_updates(properties);
        return PersonStep::Personless;
    }
    properties.remove("$process_person_profile");
    if crate::groups::invalid_group_set(event, properties) {
        return PersonStep::Drop;
    }
    if event == "$groupidentify" {
        strip_person_updates(properties);
    }
    PersonStep::Process(extract_ops(event, properties))
}

fn strip_person_updates(properties: &mut Map<String, Value>) {
    for key in ["$set", "$set_once", "$unset"] {
        properties.remove(key);
    }
}

fn is_server(properties: &Map<String, Value>) -> bool {
    properties.get("$is_server") == Some(&Value::Bool(true))
}

/// Some SDKs report `$os_name` instead of `$os`.
fn normalize_os_alias(properties: &mut Map<String, Value>) {
    if is_server(properties) || properties.contains_key("$os") {
        return;
    }
    if let Some(os_name) = properties.get("$os_name").cloned() {
        properties.insert("$os".into(), os_name);
    }
}

/// `$browser`, UTM tags and the like go to the person: latest in `$set`, first in `$set_once` as `$initial_*`.
fn lift_person_properties(properties: &mut Map<String, Value>) {
    let skip_host_os = is_server(properties);
    let mut set = None;
    let mut set_once = None;
    for key in EVENT_TO_PERSON_PROPERTIES {
        let Some(value) = properties.get(key).cloned() else {
            continue;
        };
        if skip_host_os && (key == "$os" || key == "$os_version") {
            continue;
        }
        let set = set.get_or_insert_with(|| object_or_empty(properties.get("$set")));
        let set_once = set_once.get_or_insert_with(|| object_or_empty(properties.get("$set_once")));
        set.entry(key).or_insert_with(|| value.clone());
        // Never a null first-touch value: `$set_once` would keep it forever.
        if !value.is_null() {
            set_once.entry(initial_key(key)).or_insert(value);
        }
    }
    let (Some(mut set), Some(mut set_once)) = (set, set_once) else {
        return;
    };
    if let Some(os_name) = properties.get("$os_name").filter(|_| !skip_host_os) {
        if !os_name.is_null() && !set_once.contains_key("$initial_os") {
            set_once.insert("$initial_os".into(), os_name.clone());
        }
        set.remove("$os_name");
        set_once.remove("$initial_os_name");
    }
    properties.insert("$set".into(), Value::Object(set));
    properties.insert("$set_once".into(), Value::Object(set_once));
}

fn object_or_empty(value: Option<&Value>) -> Map<String, Value> {
    match value {
        Some(Value::Object(object)) => object.clone(),
        _ => Map::new(),
    }
}

/// `$browser` → `$initial_browser`, `utm_source` → `$initial_utm_source`.
fn initial_key(key: &str) -> String {
    format!("$initial_{}", key.replacen('$', "", 1))
}

fn extract_ops(event: &str, properties: &Map<String, Value>) -> PersonOps {
    let merge = match event {
        "$create_alias" | "$merge_dangerously" => properties
            .get("alias")
            .filter(|alias| is_truthy(alias))
            .map(|alias| Merge {
                other_distinct_id: js_string(alias),
                dangerously: event == "$merge_dangerously",
            }),
        "$identify" => properties.get("$anon_distinct_id").map(|anon| Merge {
            other_distinct_id: js_string(anon),
            dangerously: false,
        }),
        _ => None,
    };
    if NO_PERSON_UPDATE_EVENTS.contains(&event) {
        return PersonOps {
            denied: true,
            merge,
            ..PersonOps::default()
        };
    }
    let set = object_or_empty(properties.get("$set"));
    let set_once = object_or_empty(properties.get("$set_once"))
        .into_iter()
        .filter(|(key, _)| !set.contains_key(key))
        .collect();
    let unset = match properties.get("$unset") {
        Some(Value::Array(keys)) => keys
            .iter()
            .filter_map(|key| key.as_str().map(str::to_owned))
            .collect(),
        Some(Value::Object(keys)) => keys.keys().cloned().collect(),
        _ => Vec::new(),
    };
    PersonOps {
        set,
        set_once,
        unset,
        denied: false,
        force: PERSON_EVENTS.contains(&event),
        merge,
    }
}

fn is_truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// The text JavaScript's `String(value)` gives, which is how PostHog reads the merge's other ID.
fn js_string(value: &Value) -> String {
    match value {
        Value::String(text) => text.clone(),
        Value::Object(_) => "[object Object]".into(),
        Value::Array(items) => items
            .iter()
            .map(|item| match item {
                Value::Null => String::new(),
                other => js_string(other),
            })
            .collect::<Vec<_>>()
            .join(","),
        other => other.to_string(),
    }
}

/// Whether a changed `key` alone is reason to rewrite the person.
pub(crate) fn is_filtered_update(key: &str) -> bool {
    FILTERED_UPDATE_PROPERTIES.contains(&key)
}

/// IDs no merge may involve: placeholders SDK users send by mistake, NUL, or over 400 characters.
pub fn is_unmergeable(distinct_id: &str) -> bool {
    const ANY_CASE: [&str; 10] = [
        "anonymous",
        "guest",
        "distinctid",
        "distinct_id",
        "id",
        "not_authenticated",
        "email",
        "undefined",
        "true",
        "false",
    ];
    const EXACT: [&str; 8] = [
        "[object Object]",
        "NaN",
        "None",
        "none",
        "null",
        "0",
        "undefined",
        "$posthog_cookieless",
    ];
    let quoted = |id: &str, list: &[&str]| {
        list.iter()
            .any(|bare| id == *bare || id == format!("'{bare}'") || id == format!("\"{bare}\""))
    };
    distinct_id.trim().is_empty()
        || quoted(&distinct_id.to_lowercase(), &ANY_CASE)
        || quoted(distinct_id, &EXACT)
        || distinct_id.contains('\0')
        || distinct_id.chars().count() > 400
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn props(value: Value) -> Map<String, Value> {
        value.as_object().unwrap().clone()
    }

    #[test]
    fn browser_and_utm_properties_go_to_the_person() {
        let mut properties = props(json!({
            "$browser": "Chrome",
            "$os_name": "Android",
            "utm_source": "news",
            "gclid": null,
            "$set": {"$browser": "Kept", "plan": "pro"},
            "$set_once": {"$initial_browser": "First"}
        }));
        let PersonStep::Process(ops) = prepare("$pageview", &mut properties) else {
            panic!("personful");
        };
        assert_eq!(properties["$os"], "Android", "OS alias fills $os");
        assert_eq!(
            Value::Object(ops.set.clone()),
            json!({"$browser": "Kept", "$os": "Android", "utm_source": "news", "gclid": null, "plan": "pro"})
        );
        assert_eq!(
            Value::Object(ops.set_once.clone()),
            json!({"$initial_browser": "First", "$initial_os": "Android", "$initial_utm_source": "news"})
        );
        assert_eq!(properties["$set"], Value::Object(ops.set));
        assert!(!ops.force && !ops.denied && ops.merge.is_none());
    }

    #[test]
    fn server_events_keep_their_host_os_off_the_person() {
        let mut properties =
            props(json!({"$is_server": true, "$os": "Linux", "$os_name": "Linux"}));
        let PersonStep::Process(ops) = prepare("signed_up", &mut properties) else {
            panic!("personful");
        };
        // Only under the raw `$os_name` keys, never `$os` or `$initial_os`.
        assert_eq!(Value::Object(ops.set), json!({"$os_name": "Linux"}));
        assert_eq!(
            Value::Object(ops.set_once),
            json!({"$initial_os_name": "Linux"})
        );
    }

    #[test]
    fn personless_events_lose_person_updates_and_person_only_ones_are_dropped() {
        let mut properties = props(json!({
            "$process_person_profile": false, "$browser": "Chrome", "$unset": ["a"]
        }));
        assert_eq!(
            prepare("$pageview", &mut properties),
            PersonStep::Personless
        );
        assert_eq!(
            Value::Object(properties),
            json!({"$process_person_profile": false, "$browser": "Chrome"})
        );
        let mut identify = props(json!({"$process_person_profile": false}));
        assert_eq!(prepare("$identify", &mut identify), PersonStep::Drop);
    }

    #[test]
    fn merges_and_ops() {
        let mut properties = props(json!({
            "$anon_distinct_id": "anon-1",
            "$set": {"email": "a@example.com"},
            "$set_once": {"email": "ignored", "first": 1},
            "$unset": {"old": true},
            "$process_person_profile": true
        }));
        let PersonStep::Process(ops) = prepare("$identify", &mut properties) else {
            panic!("personful");
        };
        assert!(!properties.contains_key("$process_person_profile"));
        assert_eq!(
            ops.merge,
            Some(Merge {
                other_distinct_id: "anon-1".into(),
                dangerously: false
            })
        );
        assert_eq!(Value::Object(ops.set_once), json!({"first": 1}));
        assert_eq!(ops.unset, ["old"]);
        assert!(ops.force);

        let alias = |value: Value, event: &str| {
            let PersonStep::Process(ops) = prepare(event, &mut props(json!({ "alias": value })))
            else {
                panic!("personful");
            };
            ops.merge
        };
        assert_eq!(alias(json!(""), "$create_alias"), None);
        assert_eq!(
            alias(json!(42), "$merge_dangerously"),
            Some(Merge {
                other_distinct_id: "42".into(),
                dangerously: true
            })
        );
        let PersonStep::Process(ops) = prepare("$exception", &mut props(json!({"$set": {"a": 1}})))
        else {
            panic!("personful");
        };
        assert!(ops.denied && ops.set.is_empty());
    }

    #[test]
    fn unmergeable_ids() {
        for id in [
            "",
            " ",
            "Anonymous",
            "'guest'",
            "\"null\"",
            "NaN",
            "0",
            "a\0b",
        ] {
            assert!(is_unmergeable(id), "{id:?}");
        }
        for id in ["nan", "user-1", "None2"] {
            assert!(!is_unmergeable(id), "{id:?}");
        }
        assert!(is_unmergeable(&"x".repeat(401)));
    }
}
