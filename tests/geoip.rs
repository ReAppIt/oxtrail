//! GeoIP (`OXTRAIL_GEOIP_DB`): PostHog's `$geoip_*` properties from a `.mmdb` this file writes itself, with
//! made-up records on documentation and private addresses.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use axum::body::Body;
use axum::http::{Request, StatusCode, header};
use oxtrail::client::Proxies;
use oxtrail::geoip::Geoip;
use oxtrail::http::{AppState, router};
use oxtrail::intake::writer::EventWriter;
use oxtrail::models::Event;
use oxtrail::persons::store;
use serde_json::{Map, Value, json};
use tower::ServiceExt;

/// The database `tests/e2e/27-geoip.spec.ts` starts Oxtrail with.
const FIXTURE: &str = "tests/fixtures/geoip.mmdb";

/// A MaxMind DB file writer: an IPv6 tree of 24-bit records, IPv4 under `::/96`.
mod mmdb {
    use std::net::IpAddr;

    use serde_json::Value;

    #[derive(Clone, Copy)]
    enum Record {
        Empty,
        Node(usize),
        Data(usize),
    }

    /// Networks and their records, in the order given; later networks must not overlap earlier ones.
    pub fn write(networks: &[(&str, Value)], database_type: &str, build_epoch: u64) -> Vec<u8> {
        let mut nodes = vec![[Record::Empty; 2]];
        let mut data = Vec::new();
        for (network, record) in networks {
            let (address, prefix) = network.split_once('/').expect("a CIDR network");
            let (bits, prefix) = match address.parse::<IpAddr>().expect("an address") {
                IpAddr::V4(ip) => (
                    u128::from(ip.to_ipv6_compatible()),
                    96 + prefix.parse::<usize>().unwrap(),
                ),
                IpAddr::V6(ip) => (u128::from(ip), prefix.parse::<usize>().unwrap()),
            };
            let offset = data.len();
            encode(record, &mut data);
            let mut node = 0;
            for depth in 0..prefix {
                let bit = usize::from((bits >> (127 - depth)) & 1 == 1);
                if depth + 1 == prefix {
                    nodes[node][bit] = Record::Data(offset);
                } else {
                    node = match nodes[node][bit] {
                        Record::Node(next) => next,
                        Record::Empty => {
                            nodes.push([Record::Empty; 2]);
                            nodes[node][bit] = Record::Node(nodes.len() - 1);
                            nodes.len() - 1
                        }
                        Record::Data(_) => panic!("{network} overlaps an earlier network"),
                    };
                }
            }
        }
        let count = nodes.len();
        let mut file = Vec::new();
        for node in &nodes {
            for record in node {
                let value = match *record {
                    Record::Empty => count,
                    Record::Node(next) => next,
                    Record::Data(offset) => count + 16 + offset,
                };
                file.extend_from_slice(&u32::try_from(value).unwrap().to_be_bytes()[1..]);
            }
        }
        file.extend_from_slice(&[0; 16]);
        file.extend_from_slice(&data);
        file.extend_from_slice(b"\xAB\xCD\xEFMaxMind.com");
        let metadata = [
            ("binary_format_major_version", Typed::U16(2)),
            ("binary_format_minor_version", Typed::U16(0)),
            ("build_epoch", Typed::U64(build_epoch)),
            ("database_type", Typed::Text(database_type)),
            (
                "description",
                Typed::Json(serde_json::json!({"en": "Oxtrail's test database"})),
            ),
            ("ip_version", Typed::U16(6)),
            ("languages", Typed::Json(serde_json::json!(["en"]))),
            ("node_count", Typed::U32(u32::try_from(count).unwrap())),
            ("record_size", Typed::U16(24)),
        ];
        control(7, metadata.len(), &mut file);
        for (key, value) in metadata {
            encode(&Value::from(key), &mut file);
            match value {
                Typed::U16(n) => unsigned(5, u64::from(n), &mut file),
                Typed::U32(n) => unsigned(6, u64::from(n), &mut file),
                Typed::U64(n) => unsigned(9, n, &mut file),
                Typed::Text(text) => encode(&Value::from(text), &mut file),
                Typed::Json(value) => encode(&value, &mut file),
            }
        }
        file
    }

    enum Typed<'a> {
        U16(u16),
        U32(u32),
        U64(u64),
        Text(&'a str),
        Json(Value),
    }

    /// JSON as MaxMind DB data: strings, doubles, the smallest unsigned type that fits, booleans, arrays and maps.
    fn encode(value: &Value, out: &mut Vec<u8>) {
        match value {
            Value::String(text) => {
                control(2, text.len(), out);
                out.extend_from_slice(text.as_bytes());
            }
            Value::Number(number) => match number.as_u64() {
                Some(n) if n <= u64::from(u16::MAX) => unsigned(5, n, out),
                Some(n) if n <= u64::from(u32::MAX) => unsigned(6, n, out),
                Some(n) => unsigned(9, n, out),
                None => {
                    control(3, 8, out);
                    out.extend_from_slice(&number.as_f64().unwrap().to_be_bytes());
                }
            },
            Value::Bool(flag) => control(14, usize::from(*flag), out),
            Value::Array(items) => {
                control(11, items.len(), out);
                for item in items {
                    encode(item, out);
                }
            }
            Value::Object(map) => {
                control(7, map.len(), out);
                for (key, item) in map {
                    encode(&Value::from(key.as_str()), out);
                    encode(item, out);
                }
            }
            Value::Null => panic!("MaxMind DB data has no null"),
        }
    }

    fn unsigned(kind: u8, value: u64, out: &mut Vec<u8>) {
        let bytes = value.to_be_bytes();
        let skip = bytes.iter().take_while(|byte| **byte == 0).count();
        control(kind, 8 - skip, out);
        out.extend_from_slice(&bytes[skip..]);
    }

    /// A control byte: the type in its top 3 bits (or 0 and an extended type byte), then the size.
    fn control(kind: u8, size: usize, out: &mut Vec<u8>) {
        let top = if kind <= 7 { kind << 5 } else { 0 };
        let (low, extra): (u8, Vec<u8>) = match size {
            0..29 => (u8::try_from(size).unwrap(), Vec::new()),
            29..285 => (29, vec![u8::try_from(size - 29).unwrap()]),
            _ => {
                let rest = u16::try_from(size - 285).unwrap();
                (30, rest.to_be_bytes().to_vec())
            }
        };
        out.push(top | low);
        if kind > 7 {
            out.push(kind - 7);
        }
        out.extend_from_slice(&extra);
    }
}

/// Oxtrail's test database: a city on 203.0.113.0/24 and 2001:db8::/32, a country on 198.51.100.0/24, and
/// records on private and loopback networks that lookups must never reach.
fn database() -> Vec<u8> {
    let milton = json!({
        "city": {"geoname_id": 5803556, "names": {"en": "Milton"}},
        "continent": {"code": "NA", "geoname_id": 6255149, "names": {"en": "North America"}},
        "country": {"geoname_id": 6252001, "iso_code": "US", "names": {"en": "United States"}},
        "location": {
            "accuracy_radius": 22,
            "latitude": 47.2513,
            "longitude": -122.3149,
            "time_zone": "America/Los_Angeles"
        },
        "postal": {"code": "98354"},
        "subdivisions": [{"geoname_id": 5815135, "iso_code": "WA", "names": {"en": "Washington"}}]
    });
    let sweden = json!({
        "continent": {"code": "EU", "names": {"en": "Europe"}},
        "country": {"iso_code": "SE", "names": {"en": "Sweden"}},
        "location": {"accuracy_radius": 100, "latitude": 59.3247, "longitude": 18.056, "time_zone": "Europe/Stockholm"}
    });
    let nowhere = json!({"country": {"iso_code": "AQ", "names": {"en": "Antarctica"}}});
    mmdb::write(
        &[
            ("203.0.113.0/24", milton.clone()),
            ("198.51.100.0/24", sweden),
            ("10.0.0.0/8", nowhere.clone()),
            ("127.0.0.0/8", nowhere.clone()),
            ("192.168.0.0/16", nowhere),
            ("2001:db8::/32", milton),
        ],
        "Oxtrail-Test-City",
        1_767_225_600,
    )
}

/// A new directory under the system's temporary one, removed when dropped.
struct Scratch(PathBuf);

impl Scratch {
    fn new() -> Self {
        let dir =
            std::env::temp_dir().join(format!("oxtrail-geoip-{}", uuid::Uuid::now_v7().simple()));
        std::fs::create_dir_all(&dir).unwrap();
        Self(dir)
    }
}

impl Drop for Scratch {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// A database file in a new temporary directory.
fn file(bytes: &[u8]) -> (Scratch, PathBuf) {
    let dir = Scratch::new();
    let path = dir.0.join("geoip.mmdb");
    std::fs::write(&path, bytes).unwrap();
    (dir, path)
}

fn enrich(geoip: &Geoip, properties: Value, client: Option<&str>) -> Value {
    let mut properties: Map<String, Value> = properties.as_object().unwrap().clone();
    geoip
        .current()
        .expect("a database")
        .enrich(&mut properties, client);
    Value::Object(properties)
}

#[test]
fn the_e2e_database_is_this_files_output() {
    let committed = std::fs::read(FIXTURE).unwrap_or_default();
    if std::env::var_os("OXTRAIL_WRITE_FIXTURES").is_some() {
        std::fs::write(FIXTURE, database()).unwrap();
    } else {
        assert!(
            committed == database(),
            "{FIXTURE} is stale: run this test with OXTRAIL_WRITE_FIXTURES=1"
        );
    }
}

#[test]
fn properties_and_person_updates_are_posthogs() {
    let (_dir, path) = file(&database());
    let geoip = Geoip::open(path);
    let enriched = enrich(&geoip, json!({"$current_url": "/"}), Some("203.0.113.7"));
    let found = json!({
        "accuracy_radius": 22,
        "city_name": "Milton",
        "continent_code": "NA",
        "continent_name": "North America",
        "country_code": "US",
        "country_name": "United States",
        "latitude": 47.2513,
        "longitude": -122.3149,
        "postal_code": "98354",
        "subdivision_1_code": "WA",
        "subdivision_1_name": "Washington",
        "time_zone": "America/Los_Angeles",
    });
    let mut event = json!({"$current_url": "/"});
    let mut set = Map::new();
    let mut set_once = Map::new();
    for key in [
        "city_confidence",
        "subdivision_2_code",
        "subdivision_2_name",
    ] {
        set.insert(format!("$geoip_{key}"), Value::Null);
        set_once.insert(format!("$initial_geoip_{key}"), Value::Null);
    }
    for (key, value) in found.as_object().unwrap() {
        event[format!("$geoip_{key}")] = value.clone();
        set.insert(format!("$geoip_{key}"), value.clone());
        set_once.insert(format!("$initial_geoip_{key}"), value.clone());
    }
    event["$set"] = Value::Object(set);
    event["$set_once"] = Value::Object(set_once);
    assert_eq!(enriched, event);

    // A record without a city clears the person's city; the SDK's own `$set` keys stay.
    let enriched = enrich(
        &geoip,
        json!({"$ip": "198.51.100.20", "$set": {"plan": "pro"}}),
        Some("203.0.113.7"),
    );
    assert_eq!(enriched["$geoip_country_code"], "SE");
    assert!(enriched.get("$geoip_city_name").is_none());
    assert!(enriched.get("$geoip_postal_code").is_none());
    assert_eq!(enriched["$set"]["plan"], "pro");
    assert_eq!(enriched["$set"]["$geoip_city_name"], Value::Null);
    assert_eq!(enriched["$set"]["$geoip_time_zone"], "Europe/Stockholm");
    assert_eq!(enriched["$set"].as_object().unwrap().len(), 16);
    assert_eq!(
        enriched["$set_once"]["$initial_geoip_country_name"],
        "Sweden"
    );
    assert_eq!(enriched["$set_once"].as_object().unwrap().len(), 15);

    // IPv6, and IPv4 written as IPv6.
    let enriched = enrich(&geoip, json!({}), Some("2001:db8::5"));
    assert_eq!(enriched["$geoip_city_name"], "Milton");
    let enriched = enrich(&geoip, json!({}), Some("::ffff:203.0.113.9"));
    assert_eq!(enriched["$geoip_city_name"], "Milton");
}

#[test]
fn lookups_are_skipped_as_the_contract_says() {
    let (_dir, path) = file(&database());
    let geoip = Geoip::open(path);
    let unchanged = |properties: Value, client: Option<&str>| {
        assert_eq!(
            enrich(&geoip, properties.clone(), client),
            properties,
            "{properties} from {client:?}"
        );
    };
    // `$geoip_disable` as Hog reads it: the string "false" is true.
    unchanged(json!({"$geoip_disable": true}), Some("203.0.113.7"));
    unchanged(json!({"$geoip_disable": "false"}), Some("203.0.113.7"));
    assert_eq!(
        enrich(
            &geoip,
            json!({"$geoip_disable": false}),
            Some("203.0.113.7")
        )["$geoip_country_code"],
        "US"
    );
    // Private and loopback addresses, though the database has records for them.
    for client in ["127.0.0.1", "10.1.2.3", "192.168.1.10", "::1", "fd00::1"] {
        unchanged(json!({}), Some(client));
    }
    unchanged(json!({"$ip": "10.1.2.3"}), Some("203.0.113.7"));
    // No address, an address without a record, and one that isn't an address.
    unchanged(json!({}), None);
    unchanged(json!({}), Some("8.8.8.8"));
    unchanged(json!({"$ip": "not an address"}), Some("203.0.113.7"));
    // `$ip` wins over the client address; an empty one doesn't count.
    assert_eq!(
        enrich(&geoip, json!({"$ip": "198.51.100.1"}), Some("203.0.113.7"))["$geoip_country_code"],
        "SE"
    );
    assert_eq!(
        enrich(&geoip, json!({"$ip": ""}), Some("203.0.113.7"))["$geoip_country_code"],
        "US"
    );
}

#[test]
fn a_missing_file_turns_lookups_off_and_a_changed_one_is_read_again() {
    let dir = Scratch::new();
    let path = dir.0.join("geoip.mmdb");
    let geoip = Geoip::open(path.clone());
    assert!(geoip.current().is_none());
    assert_eq!(geoip.describe(), Value::Null);

    std::fs::write(&path, b"not a database").unwrap();
    geoip.refresh();
    assert!(geoip.current().is_none());

    std::fs::write(&path, database()).unwrap();
    touch(&path, 1);
    geoip.refresh();
    assert_eq!(
        enrich(&geoip, json!({}), Some("203.0.113.7"))["$geoip_country_code"],
        "US"
    );
    assert_eq!(
        geoip.describe(),
        json!({"database_type": "Oxtrail-Test-City", "build_epoch": 1_767_225_600_u64, "description": "Oxtrail's test database"})
    );

    // The same modification time: not read again, so a broken copy doesn't replace the loaded one.
    std::fs::write(&path, b"broken").unwrap();
    touch(&path, 1);
    geoip.refresh();
    assert!(geoip.current().is_some());
    touch(&path, 2);
    geoip.refresh();
    assert!(
        geoip.current().is_some(),
        "a failed read keeps the database in use"
    );

    let moved = mmdb::write(
        &[("203.0.113.0/24", json!({"country": {"iso_code": "NZ"}}))],
        "Oxtrail-Test-Country",
        1_767_312_000,
    );
    std::fs::write(&path, moved).unwrap();
    touch(&path, 3);
    geoip.refresh();
    assert_eq!(
        enrich(&geoip, json!({}), Some("203.0.113.7"))["$geoip_country_code"],
        "NZ"
    );
    std::fs::remove_file(&path).unwrap();
    geoip.refresh();
    assert!(
        geoip.current().is_some(),
        "a removed file keeps the loaded copy"
    );
}

/// Sets the file's modification time to `seconds` past an arbitrary epoch.
fn touch(path: &Path, seconds: u64) {
    let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_767_225_600 + seconds);
    std::fs::File::options()
        .write(true)
        .open(path)
        .unwrap()
        .set_modified(at)
        .unwrap();
}

#[tokio::test]
async fn intake_adds_them_to_events_and_persons() {
    let (_dir, path) = file(&database());
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    let (events, writer) = EventWriter::start(db.clone(), 1_000);
    let mut state = AppState::new(db.clone(), events);
    state.geoip = Geoip::open(path);
    state.proxies = Proxies::Count(1);
    let app = router(state);

    let send = |uri: &str, body: Value, forwarded: &str| {
        Request::post(uri)
            .header(header::CONTENT_TYPE, "application/json")
            .header("x-forwarded-for", forwarded)
            .body(Body::from(body.to_string()))
            .unwrap()
    };
    let token = &project.api_token;
    // posthog-js and the mobile SDKs: the client address.
    let legacy = json!({"api_key": token, "batch": [
        {"event": "$pageview", "distinct_id": "web-1", "properties": {"$current_url": "/"}},
        {"event": "$pageview", "distinct_id": "web-2", "properties": {"$geoip_disable": true}},
    ]});
    let response = app
        .clone()
        .oneshot(send("/batch/", legacy, "203.0.113.50"))
        .await
        .unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    // posthog-node with `disableGeoip: false` behind a server: `$ip` names the user's address.
    let v1 = json!({"created_at": "2026-12-01T10:00:00Z", "batch": [{
        "uuid": uuid::Uuid::now_v7(), "event": "order_placed", "distinct_id": "node-1",
        "timestamp": "2026-12-01T10:00:00Z", "properties": {"$ip": "198.51.100.9"},
    }]});
    let request = Request::post("/i/v1/analytics/events")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", "10.0.0.2")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("posthog-sdk-info", "posthog-node/6.0.0")
        .header(header::USER_AGENT, "posthog-node/6.0.0")
        .header("posthog-attempt", "1")
        .header("posthog-request-id", uuid::Uuid::now_v7().to_string())
        .header("posthog-request-timestamp", "2026-12-01T10:00:00Z")
        .body(Body::from(v1.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    let status = response.status();
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    drop(app);
    writer.await.unwrap();

    let stored = Event::all().exec(&mut db).await.unwrap();
    let properties = |distinct_id: &str| -> Value {
        let event = stored
            .iter()
            .find(|event| event.distinct_id == distinct_id)
            .expect(distinct_id);
        serde_json::from_str(&event.properties).unwrap()
    };
    assert_eq!(properties("web-1")["$geoip_city_name"], "Milton");
    assert!(properties("web-2").get("$geoip_country_code").is_none());
    assert_eq!(properties("node-1")["$geoip_country_code"], "SE");
    let ip = stored
        .iter()
        .find(|event| event.distinct_id == "web-1")
        .and_then(|event| event.ip.clone());
    assert_eq!(ip.as_deref(), Some("203.0.113.50"));

    for (distinct_id, country) in [("web-1", "US"), ("node-1", "SE")] {
        let person = store::find(&mut db, project.id, distinct_id)
            .await
            .unwrap()
            .expect(distinct_id);
        let person: Value = serde_json::from_str(&person.properties).unwrap();
        assert_eq!(person["$geoip_country_code"], country);
        assert_eq!(person["$initial_geoip_country_code"], country);
    }
}

#[tokio::test]
async fn the_dashboard_sees_which_database_is_in_use() {
    let (_dir, path) = file(&database());
    let db = oxtrail::db::open("turso::memory:").await.unwrap();
    let (events, _writer) = EventWriter::start(db.clone(), 10);
    let mut state = AppState::new(db, events);
    state.geoip = Geoip::open(path);
    let app = router(state);
    let get = |cookie: Option<&str>| {
        let mut request = Request::get("/api/geoip/");
        if let Some(cookie) = cookie {
            request = request.header(header::COOKIE, cookie);
        }
        request.body(Body::empty()).unwrap()
    };
    let response = app.clone().oneshot(get(None)).await.unwrap();
    assert_eq!(response.status(), StatusCode::UNAUTHORIZED);

    let sign_up = Request::post("/api/signup")
        .header(header::CONTENT_TYPE, "application/json")
        .body(Body::from(
            json!({"name": "Ann", "email": "ann@example.com", "password": "correct horse battery"})
                .to_string(),
        ))
        .unwrap();
    let response = app.clone().oneshot(sign_up).await.unwrap();
    let cookie = response.headers()[header::SET_COOKIE].to_str().unwrap();
    let cookie = cookie.split(';').next().unwrap().to_owned();
    let response = app.clone().oneshot(get(Some(&cookie))).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let body = axum::body::to_bytes(response.into_body(), 1 << 20)
        .await
        .unwrap();
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(body["database"]["database_type"], "Oxtrail-Test-City");
}

/// The review's case: an event just under 1 MiB, accepted before GeoIP added its 2 KB, still is.
#[tokio::test]
async fn an_event_is_sized_without_what_geoip_adds() {
    let (_dir, path) = file(&database());
    let mut db = oxtrail::db::open("turso::memory:").await.unwrap();
    let project = oxtrail::projects::create(&mut db, "Web").await.unwrap();
    let (events, writer) = EventWriter::start(db.clone(), 1_000);
    let mut state = AppState::new(db.clone(), events);
    state.geoip = Geoip::open(path);
    state.proxies = Proxies::Count(1);
    let app = router(state);
    let token = &project.api_token;
    let pad = "x".repeat(oxtrail::intake::MAX_EVENT_BYTES - 1_000);

    let legacy = json!({"api_key": token, "event": "$pageview", "distinct_id": "legacy",
        "properties": {"pad": pad}});
    let request = Request::post("/e/")
        .header(header::CONTENT_TYPE, "application/json")
        .header("x-forwarded-for", "203.0.113.50")
        .body(Body::from(legacy.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    let v1 = json!({"created_at": "2026-12-01T10:00:00Z", "batch": [{
        "uuid": uuid::Uuid::now_v7(), "event": "order_placed", "distinct_id": "v1",
        "timestamp": "2026-12-01T10:00:00Z", "properties": {"$ip": "198.51.100.9", "pad": pad},
    }]});
    let request = Request::post("/i/v1/analytics/events")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::AUTHORIZATION, format!("Bearer {token}"))
        .header("posthog-sdk-info", "posthog-node/6.0.0")
        .header(header::USER_AGENT, "posthog-node/6.0.0")
        .header("posthog-attempt", "1")
        .header("posthog-request-id", uuid::Uuid::now_v7().to_string())
        .header("posthog-request-timestamp", "2026-12-01T10:00:00Z")
        .body(Body::from(v1.to_string()))
        .unwrap();
    let response = app.clone().oneshot(request).await.unwrap();
    assert_eq!(response.status(), StatusCode::OK);
    drop(app);
    writer.await.unwrap();

    let stored = Event::all().exec(&mut db).await.unwrap();
    for distinct_id in ["legacy", "v1"] {
        let event = stored
            .iter()
            .find(|event| event.distinct_id == distinct_id)
            .expect(distinct_id);
        assert!(
            event.properties.len() > oxtrail::intake::MAX_EVENT_BYTES,
            "{distinct_id}: {} bytes",
            event.properties.len()
        );
        let properties: Value = serde_json::from_str(&event.properties).unwrap();
        assert_eq!(properties["pad"].as_str().map(str::len), Some(pad.len()));
        assert!(
            properties.get("$geoip_country_code").is_some(),
            "{distinct_id}"
        );
    }
}
