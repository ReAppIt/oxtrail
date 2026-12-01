use crate::clock::now_ms;
use crate::models::Project;

const TOKEN_ALPHABET: &[u8; 62] = b"0123456789ABCDEFGHIJKLMNOPQRSTUVWXYZabcdefghijklmnopqrstuvwxyz";
const TOKEN_LENGTH: usize = 43;

/// Creates a project with a new random API token and the next Sentry number.
pub async fn create(db: &mut toasty::Db, name: &str) -> anyhow::Result<Project> {
    let next = Project::all()
        .exec(db)
        .await?
        .iter()
        .filter_map(|project| project.sentry_number)
        .max()
        .unwrap_or(0)
        + 1;
    let project = toasty::create!(Project {
        name,
        api_token: new_api_token()?,
        created_at_ms: now_ms(),
        sentry_number: Some(next),
    })
    .exec(db)
    .await?;
    Ok(project)
}

/// Every project, oldest first. Projects made before Sentry numbers get theirs here.
pub async fn list(db: &mut toasty::Db) -> anyhow::Result<Vec<Project>> {
    let mut projects = Project::all().exec(db).await?;
    projects.sort_by_key(|project| project.created_at_ms);
    let mut next = projects
        .iter()
        .filter_map(|project| project.sentry_number)
        .max()
        .unwrap_or(0);
    for project in projects
        .iter_mut()
        .filter(|project| project.sentry_number.is_none())
    {
        next += 1;
        toasty::update!(project {
            sentry_number: Some(next)
        })
        .exec(db)
        .await?;
    }
    Ok(projects)
}

/// `phc_` and 43 base62 characters: the shape of PostHog's project tokens.
pub fn new_api_token() -> anyhow::Result<String> {
    new_key("phc_")
}

/// `prefix` and 43 random base62 characters.
pub fn new_key(prefix: &str) -> anyhow::Result<String> {
    let mut token = String::with_capacity(prefix.len() + TOKEN_LENGTH);
    token.push_str(prefix);
    let mut bytes = [0_u8; 64];
    while token.len() < prefix.len() + TOKEN_LENGTH {
        getrandom::fill(&mut bytes).map_err(|error| anyhow::anyhow!("no randomness: {error}"))?;
        // 248 = 4 * 62: dropping larger bytes keeps every character equally likely.
        for byte in bytes.iter().filter(|byte| **byte < 248) {
            if token.len() == prefix.len() + TOKEN_LENGTH {
                break;
            }
            token.push(TOKEN_ALPHABET[usize::from(*byte % 62)] as char);
        }
    }
    Ok(token)
}
