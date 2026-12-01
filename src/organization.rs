//! The one organization of an Oxtrail instance: PostHog's API nests projects in organizations.

use serde_json::{Value, json};

pub const ID: uuid::Uuid = uuid::uuid!("0c5f8e2a-7d1b-4c3e-9a60-2f4b8d1e7c35");
pub const NAME: &str = "Oxtrail";

/// `OrganizationBasic`, as `/api/organizations/` lists it.
pub fn basic_json() -> Value {
    json!({ "id": ID, "name": NAME, "slug": "oxtrail", "logo_media_id": null, "membership_level": 8 })
}

/// The organization in full, as `/api/organizations/:id/` and `/api/users/@me/` embed it.
pub fn json() -> Value {
    json!({
        "id": ID,
        "name": NAME,
        "slug": "oxtrail",
        "membership_level": 8,
        "available_product_features": [],
        "is_ai_data_processing_approved": null,
        "enforce_2fa": null,
    })
}

/// Whether a path's organization id names this one; `@current` does.
pub fn matches(id: &str) -> bool {
    id == "@current" || uuid::Uuid::parse_str(id).is_ok_and(|id| id == ID)
}
