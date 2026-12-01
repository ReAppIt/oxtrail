use crate::clock::now_ms;
use crate::models::Project;

const TOKEN_ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const TOKEN_LENGTH: usize = 43;

/// Creates a project with a new random API token.
pub async fn create(db: &mut toasty::Db, name: &str) -> anyhow::Result<Project> {
    let project = toasty::create!(Project {
        name,
        api_token: new_api_token()?,
        created_at_ms: now_ms(),
    })
    .exec(db)
    .await?;
    Ok(project)
}

/// Every project, oldest first.
pub async fn list(db: &mut toasty::Db) -> anyhow::Result<Vec<Project>> {
    let mut projects = Project::all().exec(db).await?;
    projects.sort_by_key(|project| project.created_at_ms);
    Ok(projects)
}

/// `phc_` and 43 base62 characters: the shape of PostHog's project tokens.
pub fn new_api_token() -> anyhow::Result<String> {
    let mut token = String::with_capacity(4 + TOKEN_LENGTH);
    token.push_str("phc_");
    let mut bytes = [0_u8; 64];
    while token.len() < 4 + TOKEN_LENGTH {
        getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
        // 248 = 4 * 62: dropping larger bytes keeps every character equally likely.
        for byte in bytes.iter().filter(|byte| **byte < 248) {
            if token.len() == 4 + TOKEN_LENGTH {
                break;
            }
            token.push(TOKEN_ALPHABET[usize::from(*byte % 62)] as char);
        }
    }
    Ok(token)
}
