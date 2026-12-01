//! Fingerprints to issues, in the writer's transaction, as cymbal links them.

use toasty::Executor;

use super::ExceptionStep;
use crate::models::{ErrorFingerprint, ErrorIssue};

/// What the writer does with an `$exception` event: store it on this issue, or drop it.
pub enum Linked {
    Issue(uuid::Uuid),
    /// The issue is suppressed: its events aren't stored.
    Suppressed,
}

/// The issue of `step`'s fingerprint, made with the fingerprint when new. A resolved issue reopens.
pub async fn link(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    step: &ExceptionStep,
    timestamp_ms: i64,
    now_ms: i64,
) -> toasty::Result<Linked> {
    if let Some(found) =
        ErrorFingerprint::filter_by_project_id_and_fingerprint(project_id, &step.fingerprint)
            .first()
            .exec(db)
            .await?
    {
        let Some(mut issue) = ErrorIssue::filter_by_id(found.issue_id)
            .first()
            .exec(db)
            .await?
        else {
            return Ok(Linked::Issue(found.issue_id));
        };
        match issue.status.as_str() {
            "suppressed" => return Ok(Linked::Suppressed),
            "active" => {}
            _ => {
                toasty::update!(issue {
                    status: "active".to_owned()
                })
                .exec(db)
                .await?;
            }
        }
        return Ok(Linked::Issue(issue.id));
    }
    let issue = toasty::create!(ErrorIssue {
        project_id,
        name: Some(step.name.clone()),
        description: Some(step.description.clone()),
        status: "active".to_owned(),
        severity: step.severity.clone(),
        created_at_ms: now_ms,
    })
    .exec(db)
    .await?;
    toasty::create!(ErrorFingerprint {
        project_id,
        fingerprint: step.fingerprint.clone(),
        issue_id: issue.id,
        first_seen_ms: timestamp_ms,
    })
    .exec(db)
    .await?;
    Ok(Linked::Issue(issue.id))
}
