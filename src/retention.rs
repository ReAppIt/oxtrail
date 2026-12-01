//! Adapted from PostHog's `session_recordings/data_retention.py`, `models/team/logs_retention.py` and
//! its recordings list's expiry (MIT), see THIRD_PARTY_NOTICES.md. How long logs and recordings are
//! kept, and the job that deletes them after (docs/compat/logs.md §3, replay.md §6).

use std::time::Duration;

use tokio::task::JoinHandle;
use tokio::time::MissedTickBehavior;

use crate::intake::writer::EventWriter;
use crate::models::Project;

pub const DAY_MS: i64 = 86_400_000;

/// PostHog's `session_recording_retention_period` values and their days.
pub const RECORDING_PERIODS: [(&str, i64); 4] =
    [("30d", 30), ("90d", 90), ("1y", 365), ("5y", 365 * 5)];
/// A project without a setting keeps recordings this long: PostHog's model default.
pub const DEFAULT_RECORDING_PERIOD: &str = "30d";
/// The shortest recording period: nothing that started more recently can have expired.
const SHORTEST_RECORDING_DAYS: i64 = 30;

/// PostHog's `DEFAULT_LOGS_RETENTION_DAYS`.
pub const DEFAULT_LOGS_DAYS: i64 = 14;
const LOGS_MONTH_DAYS: i64 = 30;
const LOGS_MAX_DAYS: i64 = LOGS_MONTH_DAYS * 86;

/// The first round runs this long after start, so intake's startup and the spool recovery come first.
const FIRST_ROUND: Duration = Duration::from_secs(60);
const ROUND_INTERVAL: Duration = Duration::from_secs(60 * 60);
/// Most log rows one writer job deletes.
pub const LOGS_BATCH: u64 = 2_000;
/// Most recordings one writer job deletes, with their blocks and views.
pub const RECORDINGS_BATCH: u64 = 20;

/// The project's recording period as PostHog names it.
pub fn recording_period(project: &Project) -> &str {
    project
        .session_recording_retention_period
        .as_deref()
        .filter(|period| recording_days(period).is_some())
        .unwrap_or(DEFAULT_RECORDING_PERIOD)
}

/// Days of a `session_recording_retention_period` value; `None` for anything else.
pub fn recording_days(period: &str) -> Option<i64> {
    RECORDING_PERIODS
        .iter()
        .find(|(name, _)| *name == period)
        .map(|(_, days)| *days)
}

/// Days the project's new recordings are kept.
pub fn project_recording_days(project: &Project) -> i64 {
    recording_days(recording_period(project)).unwrap_or(SHORTEST_RECORDING_DAYS)
}

/// Days the project's logs are kept.
pub fn logs_days(project: &Project) -> i64 {
    project.logs_retention_days.unwrap_or(DEFAULT_LOGS_DAYS)
}

/// PostHog's message for a logs `retention_days` it refuses, as with custom retention on.
pub fn logs_days_error(days: i64) -> Option<String> {
    let valid = days == DEFAULT_LOGS_DAYS
        || (days > 0 && days % LOGS_MONTH_DAYS == 0 && days <= LOGS_MAX_DAYS);
    (!valid).then(|| {
        format!(
            "retention_days must be {DEFAULT_LOGS_DAYS} or a multiple of {LOGS_MONTH_DAYS} days, up to {LOGS_MAX_DAYS}"
        )
    })
}

/// When a recording that started at `start_ms` expires: the start of its UTC day plus `days`.
pub fn expiry_ms(start_ms: i64, days: i64) -> i64 {
    start_ms.div_euclid(DAY_MS) * DAY_MS + days * DAY_MS
}

/// Whole UTC days from `now_ms` to `expiry_ms`, as ClickHouse's `date_diff('DAY', now, expiry)`.
pub fn days_left(expiry_ms: i64, now_ms: i64) -> i64 {
    expiry_ms.div_euclid(DAY_MS) - now_ms.div_euclid(DAY_MS)
}

/// [`expiry_ms`] in SQL over `recordings r`; unstamped recordings take `default_days`.
pub fn expiry_sql(default_days: i64) -> String {
    format!(
        "((r.start_ms / {DAY_MS}) * {DAY_MS} + coalesce(r.retention_period_days, {default_days}) * {DAY_MS})"
    )
}

/// The earliest start a recording can have and still be kept at `now_ms`.
pub(crate) fn recording_start_cutoff(now_ms: i64) -> i64 {
    now_ms - (SHORTEST_RECORDING_DAYS - 1) * DAY_MS
}

/// What a round deleted.
#[derive(Debug, Default, PartialEq, Eq)]
pub struct Deleted {
    pub logs: u64,
    pub recordings: u64,
}

/// Starts the job: a round a minute after start, then hourly. Abort the handle to stop it.
pub fn start(db: toasty::Db, writer: EventWriter) -> JoinHandle<()> {
    tokio::spawn(async move {
        tokio::time::sleep(FIRST_ROUND).await;
        let mut rounds = tokio::time::interval(ROUND_INTERVAL);
        rounds.set_missed_tick_behavior(MissedTickBehavior::Delay);
        loop {
            rounds.tick().await;
            match run_once(&db, &writer, crate::clock::now_ms()).await {
                Ok(Deleted {
                    logs: 0,
                    recordings: 0,
                }) => {}
                Ok(deleted) => tracing::info!(
                    logs = deleted.logs,
                    recordings = deleted.recordings,
                    "deleted what passed its retention"
                ),
                Err(error) => tracing::error!(%error, "retention failed; it runs again next round"),
            }
        }
    })
}

/// Deletes every project's logs and recordings past their retention at `now_ms`, batch by batch
/// through the writer, so intake keeps its turns.
pub async fn run_once(
    db: &toasty::Db,
    writer: &EventWriter,
    now_ms: i64,
) -> anyhow::Result<Deleted> {
    let busy = |_| anyhow::anyhow!("the writer couldn't delete");
    let projects = Project::all().exec(&mut db.clone()).await?;
    let mut deleted = Deleted::default();
    for project in &projects {
        let before_us = (now_ms - logs_days(project) * DAY_MS) * 1000;
        loop {
            let count = writer
                .expire_logs(project.id, before_us)
                .await
                .map_err(busy)?;
            deleted.logs += count;
            if count < LOGS_BATCH {
                break;
            }
        }
        let default_days = project_recording_days(project);
        loop {
            let count = writer
                .expire_recordings(project.id, default_days, now_ms)
                .await
                .map_err(busy)?;
            deleted.recordings += count;
            if count < RECORDINGS_BATCH {
                break;
            }
        }
    }
    Ok(deleted)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn periods_like_posthog() {
        assert_eq!(recording_days("1y"), Some(365));
        assert_eq!(recording_days("legacy"), None);
        assert_eq!(logs_days_error(14), None);
        assert_eq!(logs_days_error(360), None);
        assert_eq!(logs_days_error(2580), None);
        for refused in [0, 7, 45, 2610] {
            assert_eq!(
                logs_days_error(refused).as_deref(),
                Some("retention_days must be 14 or a multiple of 30 days, up to 2580")
            );
        }
    }

    #[test]
    fn expiry_counts_from_the_start_of_the_day() {
        // 2026-12-01T18:00:00Z, kept 30 days: expires 2026-12-31T00:00:00Z.
        let start = 1_796_148_000_000;
        let expiry = expiry_ms(start, 30);
        assert_eq!(crate::api::rows::iso(expiry), "2026-12-31T00:00:00Z");
        assert_eq!(days_left(expiry, start), 30);
        assert_eq!(days_left(expiry, expiry - 1), 1);
        assert_eq!(days_left(expiry, expiry), 0);
    }
}
