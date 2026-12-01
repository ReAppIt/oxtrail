use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};

use crate::models::Project;

/// Why a token was refused before any project lookup.
#[derive(Debug, PartialEq, Eq)]
pub enum InvalidToken {
    Empty,
    TooLong,
    NotAscii,
    /// A personal, secret or other non-project key (`phx_`, `phs_`…).
    NotAProjectKey,
}

impl std::fmt::Display for InvalidToken {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(match self {
            Self::Empty => "empty",
            Self::TooLong => "longer than 64 bytes",
            Self::NotAscii => "not ASCII",
            Self::NotAProjectKey => "not a project API key",
        })
    }
}

/// The checks PostHog's capture makes on a project token.
pub fn validate(token: &str) -> Result<(), InvalidToken> {
    if token.is_empty() {
        return Err(InvalidToken::Empty);
    }
    if token.len() > 64 {
        return Err(InvalidToken::TooLong);
    }
    if !token.is_ascii() || token.contains('\0') {
        return Err(InvalidToken::NotAscii);
    }
    if ["phx_", "phs_", "pha_", "phr_", "phh_", "phe_"]
        .iter()
        .any(|prefix| token.starts_with(prefix))
    {
        return Err(InvalidToken::NotAProjectKey);
    }
    Ok(())
}

/// Finds projects by API token, remembering the ones it found.
#[derive(Clone)]
pub struct ProjectTokens {
    db: toasty::Db,
    // Only found tokens are kept, so unknown tokens cannot grow it; projects are never deleted yet.
    known: Arc<RwLock<HashMap<String, uuid::Uuid>>>,
    /// Bumped by every [`ProjectTokens::forget`], so a lookup that raced it isn't remembered.
    forgotten: Arc<AtomicU64>,
}

impl ProjectTokens {
    pub fn new(db: toasty::Db) -> Self {
        Self {
            db,
            known: Arc::default(),
            forgotten: Arc::default(),
        }
    }

    /// Stops answering for `token` at once, as after its project's token is reset.
    pub fn forget(&self, token: &str) {
        self.forgotten.fetch_add(1, Ordering::SeqCst);
        if let Ok(mut known) = self.known.write() {
            known.remove(token);
        }
    }

    /// The project with this token, settings included, or `None` when there is none.
    pub async fn project(&self, token: &str) -> toasty::Result<Option<Project>> {
        let Some(id) = self.project_id(token).await? else {
            return Ok(None);
        };
        let mut db = self.db.clone();
        Project::filter_by_id(id).first().exec(&mut db).await
    }

    /// The project with this token, or `None` when there is none.
    pub async fn project_id(&self, token: &str) -> toasty::Result<Option<uuid::Uuid>> {
        if let Some(id) = self
            .known
            .read()
            .ok()
            .and_then(|known| known.get(token).copied())
        {
            return Ok(Some(id));
        }
        let generation = self.forgotten.load(Ordering::SeqCst);
        let mut db = self.db.clone();
        let found = Project::filter_by_api_token(token)
            .first()
            .exec(&mut db)
            .await?;
        if let Some(project) = &found
            && let Ok(mut known) = self.known.write()
            && self.forgotten.load(Ordering::SeqCst) == generation
        {
            known.insert(token.to_owned(), project.id);
        }
        Ok(found.map(|project| project.id))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn token_rules() {
        assert_eq!(validate("phc_abc"), Ok(()));
        assert_eq!(validate(""), Err(InvalidToken::Empty));
        assert_eq!(validate(&"a".repeat(65)), Err(InvalidToken::TooLong));
        assert_eq!(validate("phx_secret"), Err(InvalidToken::NotAProjectKey));
        assert_eq!(validate("phc_ü"), Err(InvalidToken::NotAscii));
    }
}
