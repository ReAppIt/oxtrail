//! Every table is a model here. After changing one, run `toasty migrate generate --name <change>`.
//! A new field on an existing table must be `Option<T>` (see README).

/// A project; SDKs authenticate every request with its `api_token`.
#[derive(Debug, toasty::Model)]
pub struct Project {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    pub name: String,

    #[unique]
    pub api_token: String,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    /// The project's `id` in PostHog's API and in Sentry DSNs (`…/<number>`), which take only digits.
    #[unique]
    #[column("sentry_number")]
    pub number: i64,

    /// Session replay on: the SDKs' remote config asks them to record. Off when unset, as in PostHog.
    pub session_recording_opt_in: Option<bool>,

    /// Recordings keep browser console logs; on when unset, as in PostHog.
    pub capture_console_log_opt_in: Option<bool>,

    /// How long new recordings are kept: `30d`, `90d`, `1y` or `5y`; `5y` when unset, as self-hosted PostHog.
    pub session_recording_retention_period: Option<String>,

    /// Days logs are kept: 14, or a multiple of 30 up to 2580; 14 when unset, as in PostHog.
    pub logs_retention_days: Option<i64>,

    /// posthog-js captures web vitals; off when unset, as in PostHog.
    pub autocapture_web_vitals_opt_in: Option<bool>,

    /// The web vitals it captures, a JSON array of `LCP`, `CLS`, `FCP`, `INP`; all when unset.
    pub autocapture_web_vitals_allowed_metrics: Option<String>,

    /// Remote config gives the SDKs the running surveys; off when unset, as in PostHog.
    pub surveys_opt_in: Option<bool>,
}

/// One event as an SDK sent it.
#[derive(Debug, toasty::Model)]
#[allow(
    clippy::duplicated_attributes,
    reason = "three indexes, not one attribute three times"
)]
#[index(project_id, timestamp_ms, uuid)]
#[index(project_id, event, timestamp_ms, uuid, distinct_id)]
#[index(project_id, distinct_id, timestamp_ms, uuid)]
pub struct Event {
    /// The SDK's `uuid`, or a new UUIDv7 when it sent none; a repeated one is ignored.
    #[key]
    pub uuid: uuid::Uuid,

    pub project_id: uuid::Uuid,

    pub event: String,

    pub distinct_id: String,

    /// When it happened, corrected for the client's clock skew; Unix time in milliseconds.
    pub timestamp_ms: i64,

    /// When Oxtrail received it; Unix time in milliseconds.
    pub received_at_ms: i64,

    /// The event's `properties` object as JSON text.
    pub properties: String,

    /// The client's IP address, when known.
    pub ip: Option<String>,
}

/// A person: one user across every distinct ID merged into them.
#[derive(Debug, toasty::Model)]
#[index(project_id, created_at_ms)]
pub struct Person {
    /// A UUIDv5 of the project and the distinct ID the person was created for.
    #[key]
    pub id: uuid::Uuid,

    pub project_id: uuid::Uuid,

    /// Person properties, a JSON object as text.
    pub properties: String,

    /// Set once an `$identify`, `$create_alias` or `$merge_dangerously` names the person.
    pub is_identified: bool,

    /// Unix time in milliseconds of the first event; a merge keeps the earlier one.
    pub created_at_ms: i64,
}

/// Which person a distinct ID belongs to.
#[derive(Debug, toasty::Model)]
#[key(project_id, distinct_id)]
#[index(person_id)]
pub struct PersonDistinctId {
    pub project_id: uuid::Uuid,

    pub distinct_id: String,

    pub person_id: uuid::Uuid,
}

/// Someone who signs in to the dashboard.
#[derive(Debug, toasty::Model)]
pub struct User {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    /// Trimmed and lowercased.
    #[unique]
    pub email: String,

    pub name: String,

    /// Argon2id, in the PHC string format.
    pub password_hash: String,

    /// The first user to sign up.
    pub is_admin: bool,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
}

/// A signed-in browser: the cookie holds the token, the table only its hash.
#[derive(Debug, toasty::Model)]
#[index(user_id)]
pub struct Session {
    /// SHA-256 of the session token, hex.
    #[key]
    pub token_hash: String,

    pub user_id: uuid::Uuid,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    /// Unix time in milliseconds, updated at most every few minutes.
    pub last_seen_ms: i64,
}

/// A one-time link that lets `email` sign up while sign-up is closed.
#[derive(Debug, toasty::Model)]
pub struct Invitation {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    /// SHA-256 of the link's token, hex.
    #[unique]
    pub token_hash: String,

    /// Trimmed and lowercased.
    pub email: String,

    pub invited_by: uuid::Uuid,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    /// Unix time in milliseconds.
    pub expires_at_ms: i64,
}

/// A `phx_` key that signs API requests in as its user, as PostHog's personal API keys do.
#[derive(Debug, toasty::Model)]
#[index(user_id)]
pub struct PersonalApiKey {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    pub user_id: uuid::Uuid,

    pub label: String,

    /// SHA-256 of the key, hex.
    #[unique]
    pub key_hash: String,

    /// The key's last four characters, to tell keys apart.
    pub last_four: String,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    /// Unix time in milliseconds, updated at most every few minutes.
    pub last_used_at_ms: Option<i64>,
}

/// A saved insight: a query with a name, as PostHog's `insights` API keeps it.
#[derive(Debug, toasty::Model)]
#[index(project_id, last_modified_at_ms)]
pub struct Insight {
    #[key]
    #[auto]
    pub id: i64,

    /// 8 letters and digits, used in links.
    #[unique]
    pub short_id: String,

    pub project_id: uuid::Uuid,

    pub name: Option<String>,

    /// The name the dashboard made up from the query, kept as sent.
    pub derived_name: Option<String>,

    pub description: Option<String>,

    /// The query as JSON, usually an `InsightVizNode`.
    pub query: String,

    /// Tag names as a JSON array.
    pub tags: String,

    pub favorited: bool,

    pub saved: bool,

    pub deleted: bool,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    pub created_by: Option<uuid::Uuid>,

    /// Unix time in milliseconds: the last change to the name, description or query.
    pub last_modified_at_ms: i64,

    pub last_modified_by: Option<uuid::Uuid>,
}

/// A dashboard of insight and text tiles.
#[derive(Debug, toasty::Model)]
#[index(project_id)]
pub struct Dashboard {
    #[key]
    #[auto]
    pub id: i64,

    pub project_id: uuid::Uuid,

    pub name: Option<String>,

    pub description: String,

    pub pinned: bool,

    /// Tag names as a JSON array.
    pub tags: String,

    /// Filters applied to every tile, as a JSON object (`date_from`, `date_to`, `properties`).
    pub filters: String,

    pub deleted: bool,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    pub created_by: Option<uuid::Uuid>,
}

/// One tile of a dashboard: an insight, or a text.
#[derive(Debug, toasty::Model)]
#[index(dashboard_id)]
#[index(insight_id)]
pub struct DashboardTile {
    #[key]
    #[auto]
    pub id: i64,

    pub dashboard_id: i64,

    pub insight_id: Option<i64>,

    /// The text of a text tile.
    pub text: Option<String>,

    /// Grid positions as a JSON object (`{"sm": {"x", "y", "w", "h"}}`).
    pub layouts: String,

    pub color: Option<String>,

    pub deleted: bool,
}

/// An error-tracking issue: the errors that share its fingerprints.
#[derive(Debug, toasty::Model)]
#[index(project_id, created_at_ms, id)]
pub struct ErrorIssue {
    #[key]
    #[auto]
    pub id: uuid::Uuid,

    pub project_id: uuid::Uuid,

    pub name: Option<String>,

    pub description: Option<String>,

    /// `active`, `resolved` or `suppressed`.
    pub status: String,

    /// `low`, `medium`, `high` or `critical`.
    pub severity: Option<String>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    /// When it was last resolved, set only while it is; Unix time in milliseconds.
    pub resolved_at_ms: Option<i64>,

    /// What reopens it while resolved: `next_occurrence` or `new_release`; unset reads as `next_occurrence`.
    pub resolved_until: Option<String>,

    /// The newest release, by creation time, that an event of it came from while it was active.
    pub latest_release_id: Option<uuid::Uuid>,
    pub latest_release_created_at_ms: Option<i64>,

    /// The earliest `first_seen_ms` of its fingerprints; unset when it has none.
    pub first_seen_ms: Option<i64>,
}

/// Which issue a fingerprint belongs to; events find their issue through it.
#[derive(Debug, toasty::Model)]
#[allow(
    clippy::duplicated_attributes,
    reason = "two indexes, not one attribute twice"
)]
#[key(project_id, fingerprint)]
#[index(project_id, issue_id)]
#[index(project_id, first_seen_ms)]
#[unique(project_id, id)]
pub struct ErrorFingerprint {
    pub project_id: uuid::Uuid,

    pub fingerprint: String,

    pub issue_id: uuid::Uuid,

    /// When the first event with it happened; Unix time in milliseconds.
    pub first_seen_ms: i64,

    /// PostHog's fingerprint id; set on every row, the migration gave existing rows one.
    pub id: Option<uuid::Uuid>,
}

/// The one user an issue is assigned to.
#[derive(Debug, toasty::Model)]
#[key(project_id, issue_id)]
#[index(project_id, user_id)]
pub struct ErrorIssueAssignment {
    pub project_id: uuid::Uuid,

    pub issue_id: uuid::Uuid,

    pub user_id: uuid::Uuid,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
}

/// A release of a project's app, as PostHog's error tracking keeps it: a name and a version,
/// found again by their hash.
#[derive(Debug, toasty::Model)]
#[unique(project_id, hash_id)]
pub struct ErrorRelease {
    #[key]
    pub id: uuid::Uuid,

    pub project_id: uuid::Uuid,

    /// At most 128 characters; PostHog's CLI sends the SHA-512 hex of the name then the version.
    pub hash_id: String,

    pub version: String,

    /// PostHog's `project`: the app's name, such as its repository's.
    pub name: String,

    /// A JSON object as text, such as `{"git": {...}}`.
    pub metadata: Option<String>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
}

/// An uploaded symbol set, such as a minified script and its source map; its bytes are a file
/// in the data directory.
#[derive(Debug, Clone, toasty::Model)]
#[unique(project_id, reference)]
#[index(release_id)]
pub struct ErrorSymbolSet {
    #[key]
    pub id: uuid::Uuid,

    pub project_id: uuid::Uuid,

    /// PostHog's `ref`: the chunk id frames name it by.
    pub reference: String,

    pub release_id: Option<uuid::Uuid>,

    /// The CLI's hash of the content; unset while an upload is pending.
    pub content_hash: Option<String>,

    /// Bytes of the stored file; unset until an upload is finished.
    pub size: Option<i64>,

    /// When the stored file was finished; Unix time in milliseconds.
    pub uploaded_at_ms: Option<i64>,

    /// The pending upload's declared bytes, the SHA-256 of its token, and when it expires.
    pub upload_length: Option<i64>,
    pub upload_token_hash: Option<String>,
    pub upload_expires_ms: Option<i64>,

    /// Why the stored file can't be read; it isn't tried again until replaced.
    pub failure_reason: Option<String>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,

    /// The last upload or resolution that used it; Unix time in milliseconds.
    pub last_used_ms: Option<i64>,

    /// Bytes of its native index (a dSYM's), once built.
    pub index_size: Option<i64>,
}

/// A stack frame as resolution left it, with its source context, as PostHog's stack frame records.
#[derive(Debug, toasty::Model)]
#[key(project_id, raw_id)]
#[index(symbol_set_id)]
pub struct ErrorStackFrame {
    pub project_id: uuid::Uuid,

    /// `<SHA-512 hex of the raw frame>/<part>`, as on the event's resolved frame.
    pub raw_id: String,

    pub symbol_set_id: Option<uuid::Uuid>,

    /// The resolved frame as JSON.
    pub contents: String,

    pub resolved: bool,

    /// `{before, line, after}` lines of the original source as JSON, when the map holds it.
    pub context: Option<String>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
}

/// One log line from OTLP, as PostHog's logs table keeps it.
#[derive(Debug, toasty::Model)]
#[index(project_id, timestamp_us, uuid, severity_text, service_name)]
pub struct LogRecord {
    #[key]
    pub uuid: uuid::Uuid,

    pub project_id: uuid::Uuid,

    /// When it happened; Unix time in microseconds.
    pub timestamp_us: i64,

    /// When Oxtrail received it; Unix time in microseconds.
    pub observed_us: i64,

    pub body: String,

    /// `trace`, `debug`, `info`, `warn`, `error` or `fatal`.
    pub severity_text: String,

    pub severity_number: i64,

    /// The resource's `service.name`, `""` without one.
    pub service_name: String,

    /// The record's attributes as a JSON object of strings.
    pub attributes: String,

    /// The resource's attributes as a JSON object of strings; `""` once they're in `log_resources`.
    pub resource_attributes: String,

    /// Tells resources apart: a hash of their attributes, in decimal.
    pub resource_fingerprint: String,

    /// `<scope name>@<scope version>`, `""` without a scope.
    pub instrumentation_scope: String,

    pub event_name: String,

    /// Lowercase hex, `""` when unset.
    pub trace_id: String,

    pub span_id: String,
}

/// A resource's attributes, stored once for all of its log records.
#[derive(Debug, toasty::Model)]
#[key(project_id, fingerprint)]
pub struct LogResource {
    pub project_id: uuid::Uuid,

    /// Its records' `resource_fingerprint`.
    pub fingerprint: String,

    /// A JSON object of strings.
    pub attributes: String,

    /// When a record of it last arrived; Unix time in microseconds.
    pub last_seen_us: i64,
}

/// A session's recording, summed over its blocks as PostHog's `session_replay_events` does.
#[derive(Debug, toasty::Model)]
#[key(project_id, session_id)]
#[index(project_id, start_ms)]
pub struct Recording {
    pub project_id: uuid::Uuid,

    pub session_id: String,

    pub distinct_id: String,

    /// The first and last event's time; Unix time in milliseconds.
    pub start_ms: i64,
    pub end_ms: i64,

    /// The first page or screen the recording shows.
    pub first_url: Option<String>,

    pub click_count: i64,
    pub keypress_count: i64,
    pub mouse_activity_count: i64,
    pub active_ms: i64,
    pub console_log_count: i64,
    pub console_warn_count: i64,
    pub console_error_count: i64,

    /// Bytes of the stored JSON lines, before compression.
    pub size: i64,
    pub event_count: i64,
    /// Requests that sent it.
    pub message_count: i64,

    /// `web` or `mobile`.
    pub snapshot_source: String,
    pub snapshot_library: Option<String>,

    /// When the last block arrived; Unix time in milliseconds. A recording is ongoing for 5 minutes after.
    pub received_ms: i64,

    /// Days it's kept: its project's period when its first block arrived; unset before retention existed.
    pub retention_period_days: Option<i64>,
}

/// One request's events of a recording: gzipped JSON lines of `[windowId, event]`.
#[derive(Debug, toasty::Model)]
#[index(project_id, session_id)]
pub struct RecordingBlock {
    #[key]
    #[auto]
    pub id: i64,

    pub project_id: uuid::Uuid,

    pub session_id: String,

    /// The first and last event's time; Unix time in milliseconds.
    pub first_ms: i64,
    pub last_ms: i64,

    pub data: Vec<u8>,
}

/// One line of a recording's browser console, as PostHog's `log_entries` keeps them for replay filters.
#[derive(Debug, toasty::Model)]
#[allow(
    clippy::duplicated_attributes,
    reason = "two indexes, not one attribute twice"
)]
#[index(project_id, session_id)]
#[index(project_id, timestamp_ms)]
pub struct RecordingConsoleLog {
    #[key]
    #[auto]
    pub id: i64,

    pub project_id: uuid::Uuid,

    pub session_id: String,

    /// Unix time in milliseconds.
    pub timestamp_ms: i64,

    /// `info`, `warn` or `error`.
    pub level: String,

    /// The line's text items joined by spaces, each cut to 2,999 characters; at most 16 KiB.
    pub message: String,
}

/// A user has watched a recording.
#[derive(Debug, toasty::Model)]
#[key(project_id, session_id, user_id)]
pub struct RecordingView {
    pub project_id: uuid::Uuid,

    pub session_id: String,

    pub user_id: uuid::Uuid,
}

/// An event name of a project, seen or defined ahead of its first event, as PostHog's event
/// definitions keep it with what people wrote about it.
#[derive(Debug, toasty::Model)]
#[index(project_id)]
pub struct EventDefinition {
    /// A UUIDv5 of the project and the name, so the writer needs no read to find it.
    #[key]
    pub id: uuid::Uuid,

    pub project_id: uuid::Uuid,

    pub name: String,

    /// When the first and the last event of this name arrived; Unix time in milliseconds, unset until one does.
    pub created_at_ms: Option<i64>,
    pub last_seen_at_ms: Option<i64>,

    pub description: Option<String>,

    /// Tag names as a JSON array.
    pub tags: String,

    pub verified: bool,
    pub verified_at_ms: Option<i64>,
    pub verified_by: Option<uuid::Uuid>,

    pub hidden: bool,

    /// The last change people made; Unix time in milliseconds.
    pub updated_at_ms: Option<i64>,
    pub updated_by: Option<uuid::Uuid>,
}

/// A property name of a project's events or persons, as PostHog's property definitions keep it.
#[derive(Debug, toasty::Model)]
#[index(project_id, kind)]
pub struct PropertyDefinition {
    /// A UUIDv5 of the project, the kind and the name.
    #[key]
    pub id: uuid::Uuid,

    pub project_id: uuid::Uuid,

    /// PostHog's numbers: 1 an event property, 2 a person property, 3 a group property.
    pub kind: i64,

    pub name: String,

    /// `DateTime`, `String`, `Numeric`, `Boolean` or `Duration`: the first value's, until someone sets it.
    pub property_type: Option<String>,

    pub description: Option<String>,

    /// Tag names as a JSON array.
    pub tags: String,

    pub verified: bool,
    pub verified_at_ms: Option<i64>,
    pub verified_by: Option<uuid::Uuid>,

    pub hidden: bool,

    /// The last change people made; Unix time in milliseconds.
    pub updated_at_ms: Option<i64>,
    pub updated_by: Option<uuid::Uuid>,

    /// The group type a group property belongs to; unset for the other kinds.
    pub group_type_index: Option<i64>,
}

/// A property seen on an event of a name, as PostHog's `posthog_eventproperty`.
#[derive(Debug, toasty::Model)]
#[key(project_id, event, property)]
pub struct EventProperty {
    pub project_id: uuid::Uuid,

    pub event: String,

    pub property: String,
}

/// Work done once over data stored before Oxtrail did it as data arrives, and how far it got.
#[derive(Debug, toasty::Model)]
pub struct Backfill {
    /// What it fills, such as `definitions`.
    #[key]
    pub name: String,

    /// The last event done, in key order; unset before the first.
    pub after: Option<uuid::Uuid>,

    pub done: bool,

    /// The `web` fill: every event up to this `events` rowid has its web rows; unset before the first.
    pub mark: Option<i64>,
}

/// A web session as its events describe it, kept by the writer as PostHog's `sessions` table is.
#[derive(Debug, toasty::Model)]
#[key(project_id, session_id)]
#[index(project_id, start_ms)]
pub struct WebSession {
    pub project_id: uuid::Uuid,

    /// The events' `$session_id`, at most 200 bytes.
    pub session_id: String,

    /// The first and the last event by (time, uuid); Unix time in milliseconds.
    pub start_ms: i64,
    pub end_ms: i64,
    pub entry_uuid: uuid::Uuid,
    pub exit_uuid: uuid::Uuid,

    /// Stored `$pageview`s, each counted once.
    pub pageviews: i64,

    /// 1 once the session has an `$autocapture`, else 0.
    pub autocaptures: i64,

    /// The first and the last event's path; the first event's referrer and UTM properties. Texts as stored on views.
    pub entry_path: Option<String>,
    pub exit_path: Option<String>,
    pub entry_referring_domain: Option<String>,
    pub entry_utm_source: Option<String>,
    pub entry_utm_medium: Option<String>,
    pub entry_utm_campaign: Option<String>,
    pub entry_utm_term: Option<String>,
    pub entry_utm_content: Option<String>,
}

/// A stored `$pageview` or `$screen`, with the properties web analytics breaks down and filters by.
#[derive(Debug, toasty::Model)]
#[allow(
    clippy::duplicated_attributes,
    reason = "two indexes, not one attribute twice"
)]
#[index(project_id, timestamp_ms)]
#[index(project_id, screen, timestamp_ms)]
pub struct WebView {
    /// The event's uuid.
    #[key]
    pub uuid: uuid::Uuid,

    pub project_id: uuid::Uuid,

    /// Unix time in milliseconds.
    pub timestamp_ms: i64,

    /// Unset when the event has no usable `$session_id`.
    pub session_id: Option<String>,

    pub distinct_id: String,

    /// A `$screen` rather than a `$pageview`.
    pub screen: bool,

    /// `$pathname`, else the path of `$current_url`; `path_from_url` says which.
    pub path: Option<String>,
    pub path_from_url: bool,

    /// Each property's text as filters read it (`true`, `12`, JSON for objects), at most 2 KiB.
    pub host: Option<String>,
    pub referring_domain: Option<String>,
    pub utm_source: Option<String>,
    pub utm_medium: Option<String>,
    pub utm_campaign: Option<String>,
    pub browser: Option<String>,
    pub os: Option<String>,
    pub device_type: Option<String>,
    pub country: Option<String>,
    pub language: Option<String>,
    pub screen_name: Option<String>,
}

/// A project's group type and the index its events' `$group_<index>` use, as PostHog's group type mapping.
#[derive(Debug, toasty::Model)]
#[key(project_id, group_type_index)]
pub struct GroupType {
    pub project_id: uuid::Uuid,

    /// 0 to 4, the smallest free one when the type was first named.
    pub group_type_index: i64,

    /// As the SDKs name it, such as `company`; at most 400 characters.
    pub group_type: String,

    pub name_singular: Option<String>,
    pub name_plural: Option<String>,

    /// The timestamp of the first event naming it; Unix time in milliseconds.
    pub created_at_ms: i64,
}

/// A group of a project, with the properties `$groupidentify` and the API set.
#[derive(Debug, toasty::Model)]
#[key(project_id, group_type_index, group_key)]
#[index(project_id, group_type_index, created_at_ms)]
pub struct Group {
    pub project_id: uuid::Uuid,

    pub group_type_index: i64,

    pub group_key: String,

    /// A JSON object.
    pub properties: String,

    /// The earliest event timestamp that set it; Unix time in milliseconds.
    pub created_at_ms: i64,
}

/// A feature flag, as PostHog's `posthog_featureflag` keeps it.
#[derive(Debug, Clone, toasty::Model)]
#[unique(project_id, key)]
pub struct FeatureFlag {
    #[key]
    #[auto]
    pub id: i64,

    pub project_id: uuid::Uuid,

    /// Unique in the project, soft-deleted flags included.
    pub key: String,

    /// PostHog's `name`: the flag's description.
    pub name: String,

    /// The v1 targeting as a JSON object, normalised on write.
    pub filters: String,

    pub active: bool,
    pub deleted: bool,
    pub archived: bool,

    /// 1 on create, one more on every change.
    pub version: i64,

    pub ensure_experience_continuity: bool,
    pub is_remote_configuration: bool,

    /// `all`, `client` or `server`.
    pub evaluation_runtime: String,

    /// `distinct_id` or `device_id`.
    pub bucketing_identifier: String,

    /// Tag names as a JSON array.
    pub tags: String,

    /// Evaluation context names as a JSON array.
    pub evaluation_contexts: String,

    /// What created it, such as `surveys`; the API never shows it.
    pub creation_context: Option<String>,

    pub created_by: Option<uuid::Uuid>,
    pub last_modified_by: Option<uuid::Uuid>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
    pub updated_at_ms: i64,

    /// Bytes the flag holds once compiled (`flags::model::Flag::weight`); `None` on rows written before it.
    pub weight: Option<i64>,
}

/// A person's bucketing key for one experience-continuity flag, PostHog's `posthog_featureflaghashkeyoverride`.
#[derive(Debug, toasty::Model)]
#[key(project_id, person_id, feature_flag_key)]
pub struct FlagHashKeyOverride {
    pub project_id: uuid::Uuid,

    pub person_id: uuid::Uuid,

    pub feature_flag_key: String,

    /// The `$anon_distinct_id` the person had when the flag first needed it.
    pub hash_key: String,
}

/// Stored `$feature_flag_called` events of one flag key, UTC day and response; the writer counts them.
#[derive(Debug, toasty::Model)]
#[key(project_id, flag_key, day, response)]
pub struct FlagCall {
    pub project_id: uuid::Uuid,

    /// The event's `$feature_flag`.
    pub flag_key: String,

    /// The event's UTC day, in days since the Unix epoch.
    pub day: i64,

    /// `$feature_flag_response` as text: a variant, `true`, `false`, or `null`; past 64 in a day, `$other`.
    pub response: String,

    pub count: i64,
}

/// The latest stored `$feature_flag_called` event of one flag key, PostHog's `last_called_at`.
#[derive(Debug, toasty::Model)]
#[key(project_id, flag_key)]
pub struct FlagLastCall {
    pub project_id: uuid::Uuid,

    pub flag_key: String,

    /// The event's time; Unix time in milliseconds.
    pub last_at_ms: i64,
}

/// A survey the SDKs show, as PostHog's `posthog_survey`; the JSON fields are stored as validated.
#[derive(Debug, Clone, toasty::Model)]
#[key(project_id, id)]
#[unique(project_id, name)]
#[index(project_id, created_at_ms)]
pub struct Survey {
    pub project_id: uuid::Uuid,

    /// A UUIDv7.
    pub id: uuid::Uuid,

    /// At most 400 characters.
    pub name: String,

    /// Never in what the SDKs fetch.
    pub description: String,

    /// `popover`, `widget` or `api`.
    #[column("type")]
    pub kind: String,

    /// A JSON array; every question has an `id`.
    pub questions: String,

    /// JSON objects, as given.
    pub conditions: Option<String>,
    pub appearance: Option<String>,

    /// `once`, `recurring` or `always`.
    pub schedule: Option<String>,

    /// Unix time in milliseconds: launched, stopped.
    pub start_date_ms: Option<i64>,
    pub end_date_ms: Option<i64>,

    pub archived: bool,

    /// Response submissions after which the writer stops the survey.
    pub responses_limit: Option<i64>,

    pub enable_partial_responses: Option<bool>,

    /// A JSON object of language codes, and the language of the untranslated text.
    pub translations: Option<String>,
    pub base_language: Option<String>,

    pub created_by: Option<uuid::Uuid>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
    pub updated_at_ms: i64,

    /// Distinct submissions sent, as the responses limit counts them; written by the writer only, `None` for 0.
    pub submissions: Option<i64>,
}

/// A submission with a response event, as the writer keeps it: its latest response, and whether one was sent.
#[derive(Debug, toasty::Model)]
#[key(project_id, survey_id, submission)]
pub struct SurveySubmission {
    pub project_id: uuid::Uuid,
    pub survey_id: uuid::Uuid,
    /// As [`SurveyEvent::submission`].
    pub submission: String,
    /// The latest response event, by time then uuid: Unix time in milliseconds, and its uuid.
    pub latest_ms: i64,
    pub latest_uuid: uuid::Uuid,
    /// A `survey sent` came, so the responses limit counts it.
    pub sent: bool,
}

/// A survey response a member archived: results leave it out when asked to.
#[derive(Debug, toasty::Model)]
#[key(project_id, survey_id, response_uuid)]
pub struct SurveyArchivedResponse {
    pub project_id: uuid::Uuid,
    pub survey_id: uuid::Uuid,
    /// The uuid of the response's event, as the responses list gives it.
    pub response_uuid: uuid::Uuid,
    /// Unix time in milliseconds.
    pub archived_at_ms: i64,
}

/// A stored `survey shown`, `survey sent`, `survey dismissed` or `survey abandoned`, as survey results read it.
#[derive(Debug, toasty::Model)]
#[key(project_id, uuid)]
#[index(project_id, survey_id, kind, timestamp_ms)]
pub struct SurveyEvent {
    pub project_id: uuid::Uuid,

    /// The event's uuid.
    pub uuid: uuid::Uuid,

    /// The event's `$survey_id`, a survey of the project.
    pub survey_id: uuid::Uuid,

    /// `shown`, `sent`, `dismissed` or `abandoned`.
    pub kind: String,

    /// The event's time; Unix time in milliseconds.
    pub timestamp_ms: i64,

    pub distinct_id: String,

    /// `$survey_submission_id` when set and not empty, else the event's uuid.
    pub submission: String,

    /// `$survey_iteration`.
    pub iteration: Option<i64>,

    /// `$survey_completed` of a `survey sent`; `$survey_partially_completed` of a dismissal or abandonment.
    pub completed: Option<bool>,
    pub partially_completed: Option<bool>,

    /// The event's `$survey_response…` properties, a JSON object; `None` when there are none.
    pub answers: Option<String>,
}

/// A note pinned to a date on charts, as PostHog's `posthog_annotation` keeps it (docs/compat/annotations.md).
#[derive(Debug, toasty::Model)]
#[allow(
    clippy::duplicated_attributes,
    reason = "two indexes, not one attribute twice"
)]
#[index(project_id, deleted, date_marker_ms, id)]
#[index(project_id, scope, deleted, date_marker_ms, id)]
pub struct Annotation {
    #[key]
    #[auto]
    pub id: i64,

    /// The project that owns it; an `organization` one shows in every project of its organization.
    pub project_id: uuid::Uuid,

    pub organization_id: uuid::Uuid,

    /// At most 8,192 characters.
    pub content: Option<String>,

    /// Where it stands on a time axis; Unix time in milliseconds.
    pub date_marker_ms: Option<i64>,

    /// `dashboard_item` (an insight), `dashboard`, `project` or `organization`.
    pub scope: String,

    /// The insight and dashboard it was made from, each of the owning project.
    pub insight_id: Option<i64>,
    pub dashboard_id: Option<i64>,

    /// At most 16 characters; never blank.
    pub emoji: Option<String>,

    /// `USR` or `GIT`.
    pub creation_type: String,

    /// `true`: kept out of the portal's charts and list, still served by the API.
    pub hidden_in_user_interface: Option<bool>,

    pub deleted: bool,

    pub created_by: Option<uuid::Uuid>,

    /// Unix time in milliseconds.
    pub created_at_ms: i64,
    pub updated_at_ms: i64,
}
