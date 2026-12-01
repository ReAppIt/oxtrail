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
}

/// One event as an SDK sent it.
#[derive(Debug, toasty::Model)]
#[index(project_id, timestamp_ms)]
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
