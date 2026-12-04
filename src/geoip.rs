//! Adapted from PostHog's `template-geoip` transformation (MIT), see THIRD_PARTY_NOTICES.md. Events and persons
//! get its `$geoip_*` properties from the operator's `OXTRAIL_GEOIP_DB` file (docs/compat/intake.md §9).

use std::net::IpAddr;
use std::path::PathBuf;
use std::sync::{Arc, RwLock};
use std::time::{Duration, SystemTime};

use maxminddb::geoip2::City;
use serde_json::{Map, Value, json};

use crate::intake::json_len;

/// The keys PostHog's GeoIP transformation always writes to `$set` and `$set_once`, `null` when not found.
const KEYS: [&str; 15] = [
    "city_name",
    "city_confidence",
    "subdivision_2_name",
    "subdivision_2_code",
    "subdivision_1_name",
    "subdivision_1_code",
    "country_name",
    "country_code",
    "continent_name",
    "continent_code",
    "postal_code",
    "latitude",
    "longitude",
    "accuracy_radius",
    "time_zone",
];
/// How often the file's modification time is checked, as PostHog refreshes its database hourly.
pub const REFRESH: Duration = Duration::from_secs(60 * 60);

/// The configured database, swapped in place when its file changes; cheap to clone.
#[derive(Clone, Default)]
pub struct Geoip {
    path: Option<Arc<PathBuf>>,
    current: Arc<RwLock<Option<Arc<Database>>>>,
}

/// One loaded `.mmdb` file.
pub struct Database {
    reader: maxminddb::Reader<Vec<u8>>,
    modified: Option<SystemTime>,
}

impl Geoip {
    /// Reads `path` now; a missing or unreadable file logs a warning and leaves lookups off until it reads.
    pub fn open(path: PathBuf) -> Self {
        let geoip = Self {
            path: Some(Arc::new(path)),
            current: Arc::default(),
        };
        geoip.refresh();
        geoip
    }

    /// The database lookups use now, if any.
    pub fn current(&self) -> Option<Arc<Database>> {
        self.current
            .read()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone()
    }

    /// Reads the file again when its modification time changed; a failed read keeps the database in use.
    pub fn refresh(&self) {
        let Some(path) = self.path.as_deref() else {
            return;
        };
        let modified = std::fs::metadata(path)
            .and_then(|meta| meta.modified())
            .ok();
        let current = self.current();
        if current
            .as_ref()
            .is_some_and(|database| modified.is_none() || database.modified == modified)
        {
            if modified.is_none() {
                tracing::warn!(path = %path.display(), "the GeoIP database is gone; the loaded copy stays in use");
            }
            return;
        }
        match maxminddb::Reader::open_readfile(path) {
            Ok(reader) => {
                let meta = reader.metadata();
                tracing::info!(
                    path = %path.display(),
                    database_type = %meta.database_type,
                    build_epoch = meta.build_epoch,
                    "GeoIP database loaded"
                );
                *self
                    .current
                    .write()
                    .unwrap_or_else(std::sync::PoisonError::into_inner) =
                    Some(Arc::new(Database { reader, modified }));
            }
            Err(error) => tracing::warn!(
                path = %path.display(),
                %error,
                "the GeoIP database could not be read; events get no $geoip properties until it can"
            ),
        }
    }

    /// Checks the file every [`REFRESH`]; nothing to do without a path.
    pub fn spawn_refresh(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.path.as_ref()?;
        let geoip = self.clone();
        Some(tokio::spawn(async move {
            let mut ticks = tokio::time::interval(REFRESH);
            ticks.tick().await;
            loop {
                ticks.tick().await;
                let geoip = geoip.clone();
                let _ = tokio::task::spawn_blocking(move || geoip.refresh()).await;
            }
        }))
    }

    /// The loaded database's `database_type`, `build_epoch` and English `description`; `null` when none is.
    pub fn describe(&self) -> Value {
        self.current().map_or(Value::Null, |database| {
            let meta = database.reader.metadata();
            json!({
                "database_type": meta.database_type,
                "build_epoch": meta.build_epoch,
                "description": meta.description.get("en"),
            })
        })
    }
}

impl Database {
    /// Adds what PostHog's GeoIP transformation adds to an event's properties, `$set` and `$set_once`, and returns
    /// at least the bytes that adds to their JSON. The address is a non-empty `$ip` property, else `client`; nothing
    /// for `$geoip_disable` or a private one.
    pub fn enrich(&self, properties: &mut Map<String, Value>, client: Option<&str>) -> usize {
        if properties.get("$geoip_disable").is_some_and(truthy) {
            return 0;
        }
        let address = match properties.get("$ip") {
            Some(Value::String(ip)) if !ip.is_empty() => Some(ip.as_str()),
            Some(value) if truthy(value) => None,
            _ => client,
        };
        let Some(ip) = address
            .and_then(|text| text.trim().parse::<IpAddr>().ok())
            .map(|ip| ip.to_canonical())
            .filter(|ip| public(*ip))
        else {
            return 0;
        };
        let Ok(found) = self.reader.lookup(ip) else {
            return 0;
        };
        let Ok(Some(city)) = found.decode::<City>() else {
            return 0;
        };
        let values = values(&city);
        let mut set: Map<String, Value> = KEYS
            .iter()
            .map(|key| (format!("$geoip_{key}"), Value::Null))
            .collect();
        let mut set_once: Map<String, Value> = KEYS
            .iter()
            .map(|key| (format!("$initial_geoip_{key}"), Value::Null))
            .collect();
        let mut bytes = 0;
        for (key, value) in values {
            let property = format!("$geoip_{key}");
            bytes += json_len(&property) + json_len(&value) + 2;
            properties.insert(property.clone(), value.clone());
            set.insert(property, value.clone());
            set_once.insert(format!("$initial_geoip_{key}"), value);
        }
        for (key, added) in [("$set", set), ("$set_once", set_once)] {
            // As a new member, an upper bound of what merging into an existing one adds.
            bytes += json_len(&key) + json_len(&added) + 2;
            match properties.get_mut(key) {
                Some(Value::Object(existing)) => existing.extend(added),
                _ => {
                    properties.insert(key.into(), Value::Object(added));
                }
            }
        }
        bytes
    }
}

/// The person properties PostHog's `/flags` adds from GeoIP, as strings.
const FLAG_KEYS: [(&str, &str); 11] = [
    ("city_name", "$geoip_city_name"),
    ("country_name", "$geoip_country_name"),
    ("country_code", "$geoip_country_code"),
    ("continent_name", "$geoip_continent_name"),
    ("continent_code", "$geoip_continent_code"),
    ("postal_code", "$geoip_postal_code"),
    ("time_zone", "$geoip_time_zone"),
    ("subdivision_1_code", "$geoip_subdivision_1_code"),
    ("subdivision_1_name", "$geoip_subdivision_1_name"),
    ("subdivision_2_code", "$geoip_subdivision_2_code"),
    ("subdivision_2_name", "$geoip_subdivision_2_name"),
];

impl Database {
    /// PostHog's 11 `/flags` GeoIP properties of a public address, those the record has; none for others.
    pub fn flag_properties(&self, client: Option<IpAddr>) -> Vec<(&'static str, String)> {
        let Some(ip) = client.map(|ip| ip.to_canonical()).filter(|ip| public(*ip)) else {
            return Vec::new();
        };
        let Ok(Some(city)) = self
            .reader
            .lookup(ip)
            .and_then(|found| found.decode::<City>())
        else {
            return Vec::new();
        };
        let values: std::collections::HashMap<String, Value> = values(&city).into_iter().collect();
        FLAG_KEYS
            .iter()
            .filter_map(|(field, key)| match values.get(*field) {
                Some(Value::String(text)) => Some((*key, text.clone())),
                _ => None,
            })
            .collect()
    }
}

/// The record's values by PostHog's key names, only those it has.
fn values(city: &City) -> Vec<(String, Value)> {
    let text = |value: Option<&str>| value.map(|text| Value::String(text.to_owned()));
    let mut values = vec![
        ("city_name".to_owned(), text(city.city.names.english)),
        ("country_name".to_owned(), text(city.country.names.english)),
        ("country_code".to_owned(), text(city.country.iso_code)),
        (
            "continent_name".to_owned(),
            text(city.continent.names.english),
        ),
        ("continent_code".to_owned(), text(city.continent.code)),
        ("postal_code".to_owned(), text(city.postal.code)),
        (
            "latitude".to_owned(),
            city.location.latitude.map(Value::from),
        ),
        (
            "longitude".to_owned(),
            city.location.longitude.map(Value::from),
        ),
        (
            "accuracy_radius".to_owned(),
            city.location.accuracy_radius.map(Value::from),
        ),
        ("time_zone".to_owned(), text(city.location.time_zone)),
    ];
    for (index, subdivision) in city.subdivisions.iter().enumerate() {
        let number = index + 1;
        values.push((
            format!("subdivision_{number}_code"),
            text(subdivision.iso_code),
        ));
        values.push((
            format!("subdivision_{number}_name"),
            text(subdivision.names.english),
        ));
    }
    values
        .into_iter()
        .filter_map(|(key, value)| value.map(|value| (key, value)))
        .collect()
}

/// Hog's truthiness, which is JavaScript's: `false`, `null`, `0` and `""` are false.
fn truthy(value: &Value) -> bool {
    match value {
        Value::Null => false,
        Value::Bool(flag) => *flag,
        Value::Number(number) => number.as_f64().is_some_and(|n| n != 0.0),
        Value::String(text) => !text.is_empty(),
        Value::Array(_) | Value::Object(_) => true,
    }
}

/// Not loopback, private, link-local, unique-local, shared (CGNAT) or unspecified.
fn public(ip: IpAddr) -> bool {
    match ip {
        IpAddr::V4(ip) => {
            let [first, second, ..] = ip.octets();
            !(ip.is_loopback()
                || ip.is_private()
                || ip.is_link_local()
                || ip.is_unspecified()
                || ip.is_broadcast()
                || (first == 100 && (64..128).contains(&second)))
        }
        IpAddr::V6(ip) => {
            !(ip.is_loopback()
                || ip.is_unspecified()
                || ip.is_unique_local()
                || ip.is_unicast_link_local())
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn only_public_addresses_are_looked_up() {
        for ip in [
            "127.0.0.1",
            "10.1.2.3",
            "172.16.0.1",
            "192.168.1.1",
            "169.254.0.1",
            "100.64.0.1",
            "0.0.0.0",
            "::1",
            "fd00::1",
            "fe80::1",
            "::",
        ] {
            assert!(!public(ip.parse().unwrap()), "{ip}");
        }
        for ip in ["81.2.69.142", "100.128.0.1", "2001:db8::1", "8.8.8.8"] {
            assert!(public(ip.parse().unwrap()), "{ip}");
        }
    }

    #[test]
    fn disable_is_read_as_hog_reads_it() {
        for value in [
            json!(true),
            json!(1),
            json!("false"),
            json!("no"),
            json!([]),
        ] {
            assert!(truthy(&value), "{value}");
        }
        for value in [json!(false), json!(0), json!(""), Value::Null] {
            assert!(!truthy(&value), "{value}");
        }
    }
}
