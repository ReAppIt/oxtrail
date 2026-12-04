//! Fingerprints to issues, in the writer's transaction, as cymbal links them; the release rules follow PostHog's
//! `products/error_tracking/backend/models.py` (MIT, Copyright (c) 2023 PostHog).

use toasty::Executor;
use toasty::stmt::Type;

use super::ExceptionStep;
use crate::api::rows::Binds;
use crate::models::{ErrorFingerprint, ErrorIssue};

/// The primary key of `error_fingerprints`: Turso 0.8.4 seeks another index by `project_id` alone unless told.
pub const FINGERPRINT_KEY: &str = "sqlite_autoindex_error_fingerprints_1";

/// What the writer does with an `$exception` event: store it on this issue, or drop it.
pub enum Linked {
    Issue(uuid::Uuid),
    /// The issue is suppressed: its events aren't stored.
    Suppressed,
}

/// An issue's status and latest release, as the release rules read them.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct State<'a> {
    pub status: &'a str,
    pub resolved_until: Option<&'a str>,
    pub latest_release_created_at_ms: Option<i64>,
}

/// Whether an occurrence from a release created at `release_ms` (`None` without one) reopens a resolved issue:
/// always, unless it is resolved until a new release and that release is no newer than its latest.
pub fn reopens(issue: State<'_>, release_ms: Option<i64>) -> bool {
    if issue.status != "resolved" {
        return false;
    }
    match (
        issue.resolved_until,
        issue.latest_release_created_at_ms,
        release_ms,
    ) {
        (Some("new_release"), Some(latest), Some(release)) => release > latest,
        _ => true,
    }
}

/// The issue of `step`'s fingerprint, made with the fingerprint when new. A resolved issue reopens as [`reopens`]
/// says; an issue that is active afterwards takes a newer release as its latest.
pub async fn link(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    step: &ExceptionStep,
    timestamp_ms: i64,
    now_ms: i64,
) -> toasty::Result<Linked> {
    if let Some(found) = issue_of(db, project_id, &step.fingerprint).await? {
        let Some(mut issue) = ErrorIssue::filter_by_id(found).first().exec(db).await? else {
            return Ok(Linked::Issue(found));
        };
        if issue.status == "suppressed" {
            return Ok(Linked::Suppressed);
        }
        let state = State {
            status: &issue.status,
            resolved_until: issue.resolved_until.as_deref(),
            latest_release_created_at_ms: issue.latest_release_created_at_ms,
        };
        let reopen = reopens(state, step.release.map(|(_, created)| created));
        let newer = step.release.filter(|(_, created)| {
            (issue.status == "active" || reopen)
                && issue
                    .latest_release_created_at_ms
                    .is_none_or(|latest| *created > latest)
        });
        if reopen || newer.is_some() {
            let (release_id, release_ms) = match newer {
                Some((id, created)) => (Some(id), Some(created)),
                None => (issue.latest_release_id, issue.latest_release_created_at_ms),
            };
            let (status, resolved_at_ms, resolved_until) = match reopen {
                true => ("active".to_owned(), None, None),
                false => (
                    issue.status.clone(),
                    issue.resolved_at_ms,
                    issue.resolved_until.clone(),
                ),
            };
            toasty::update!(issue {
                status: status,
                resolved_at_ms: resolved_at_ms,
                resolved_until: resolved_until,
                latest_release_id: release_id,
                latest_release_created_at_ms: release_ms,
            })
            .exec(db)
            .await?;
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
        latest_release_id: step.release.map(|(id, _)| id),
        latest_release_created_at_ms: step.release.map(|(_, created)| created),
        first_seen_ms: Some(timestamp_ms),
    })
    .exec(db)
    .await?;
    toasty::create!(ErrorFingerprint {
        project_id,
        fingerprint: step.fingerprint.clone(),
        issue_id: issue.id,
        first_seen_ms: timestamp_ms,
        id: Some(uuid::Uuid::now_v7()),
    })
    .exec(db)
    .await?;
    Ok(Linked::Issue(issue.id))
}

/// The issue `fingerprint` of `project` belongs to, by one seek of [`FINGERPRINT_KEY`].
pub async fn issue_of(
    db: &mut dyn Executor,
    project_id: uuid::Uuid,
    fingerprint: &str,
) -> toasty::Result<Option<uuid::Uuid>> {
    let mut binds = Binds::new(project_id);
    let sql = issue_of_sql(&mut binds, fingerprint);
    let rows = binds.query_on(db, &sql, &[Type::Bytes]).await?;
    Ok(rows.first().map(|row| row.uuid(0)))
}

pub(crate) fn issue_of_sql(binds: &mut Binds, fingerprint: &str) -> String {
    format!(
        "SELECT issue_id FROM error_fingerprints INDEXED BY {FINGERPRINT_KEY} WHERE project_id = ?1 AND fingerprint = {}",
        binds.text(fingerprint)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn resolved(until: Option<&str>, latest: Option<i64>) -> State<'_> {
        State {
            status: "resolved",
            resolved_until: until,
            latest_release_created_at_ms: latest,
        }
    }

    /// MOD 386-408: only a newer release, or none on either side, reopens an issue resolved until a new release.
    #[test]
    fn a_new_release_reopens_only_what_waits_for_one() {
        let until = Some("new_release");
        assert!(reopens(resolved(until, Some(10)), Some(11)));
        assert!(!reopens(resolved(until, Some(10)), Some(10)));
        assert!(!reopens(resolved(until, Some(10)), Some(9)));
        assert!(
            reopens(resolved(until, Some(10)), None),
            "an event without a release"
        );
        assert!(
            reopens(resolved(until, None), Some(1)),
            "an issue without a release"
        );
        for until in [None, Some("next_occurrence")] {
            assert!(reopens(resolved(until, Some(10)), Some(9)));
            assert!(reopens(resolved(until, Some(10)), None));
        }
        for status in ["active", "suppressed"] {
            let state = State {
                status,
                ..resolved(Some("new_release"), Some(10))
            };
            assert!(!reopens(state, Some(11)));
        }
    }
}
