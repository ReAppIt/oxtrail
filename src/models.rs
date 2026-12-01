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
