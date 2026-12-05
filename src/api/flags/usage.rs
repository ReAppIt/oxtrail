//! What the `flag_calls` rollup tells the API (docs/compat/flags.md §5): `last_called_at`, PostHog's `status/`, and
//! Oxtrail's `usage/`, calls a day by response. Nothing here reads `events`.

use std::collections::{BTreeMap, HashMap};

use axum::Json;
use axum::extract::{Path, RawQuery, State};
use axum::http::Uri;
use axum::response::{IntoResponse, Response};
use serde_json::json;
use toasty::stmt::Type;

use super::{find, refused};
use crate::api::rows::{Binds, iso};
use crate::api::unavailable;
use crate::auth::CurrentUser;
use crate::flags::calls::{self, OTHER};
use crate::flags::status;
use crate::flags::store;
use crate::flags::validate::Invalid;
use crate::http::AppState;
use crate::models::Project;

/// Days `usage/` answers when the request names none.
pub const DEFAULT_DAYS: i64 = 30;
/// Days one `usage/` request may name.
pub const MAX_DAYS: i64 = 365;
/// Responses `usage/` answers one by one; the rest are summed under `$other`.
pub const MAX_SERIES: usize = 25;

const LAST_CALLS: &str = "SELECT f.key, c.last_at_ms FROM feature_flags f \
     JOIN flag_last_calls c ON c.project_id = f.project_id AND c.flag_key = f.key WHERE f.project_id = ?1";
const LAST_CALL: &str =
    "SELECT last_at_ms FROM flag_last_calls WHERE project_id = ?1 AND flag_key = ?2";
const DAYS: &str = "SELECT day, response, count FROM flag_calls \
     WHERE project_id = ?1 AND flag_key = ?2 AND day >= ?3 AND day <= ?4";

/// The latest call of each of the project's flags (deleted ones too) that has one, by key.
pub(super) async fn last_calls(
    state: &AppState,
    project: uuid::Uuid,
) -> Result<HashMap<String, i64>, Response> {
    let rows = Binds::new(project)
        .query(&state.db, LAST_CALLS, &[Type::String, Type::I64])
        .await
        .map_err(unavailable)?;
    Ok(rows.iter().map(|row| (row.text(0), row.int(1))).collect())
}

/// The latest call of the flag `key`, if any.
pub(super) async fn last_call(
    state: &AppState,
    project: uuid::Uuid,
    key: &str,
) -> Result<Option<i64>, Response> {
    let mut binds = Binds::new(project);
    binds.text(key);
    let rows = binds
        .query(&state.db, LAST_CALL, &[Type::I64])
        .await
        .map_err(unavailable)?;
    Ok(rows.first().map(|row| row.int(0)))
}

/// `GET feature_flags/<id>/status/`: PostHog's staleness and rollout summary of the flag.
pub(super) async fn flag_status(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
) -> Response {
    let (project, flag) = match find(&state, &project, &flag, &uri).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let last = match last_call(&state, project.id, &flag.key).await {
        Ok(last) => last,
        Err(response) => return response,
    };
    let filters = store::filters(&flag);
    let checked = status::check(&flag, &filters, last, crate::clock::now_ms());
    Json(json!({
        "status": checked.status.value(),
        "reason": checked.reason,
        "reason_states_rollout": checked.reason_states_rollout,
        "rollout": status::rollout_summary(&filters),
    }))
    .into_response()
}

/// `days` of a `usage/` query: [`DEFAULT_DAYS`] when absent, as DRF's `IntegerField(min_value=1, max_value=365)`.
fn days(query: Option<&str>) -> Result<i64, Invalid> {
    let sent = form_urlencoded::parse(query.unwrap_or_default().as_bytes())
        .filter(|(key, _)| key == "days")
        .last()
        .map(|(_, value)| value.into_owned());
    let Some(sent) = sent else {
        return Ok(DEFAULT_DAYS);
    };
    let days: i64 = sent
        .trim()
        .parse()
        .map_err(|_| Invalid::new(Some("days"), "invalid", "A valid integer is required."))?;
    if days < 1 {
        return Err(Invalid::new(
            Some("days"),
            "min_value",
            "Ensure this value is greater than or equal to 1.",
        ));
    }
    if days > MAX_DAYS {
        return Err(Invalid::new(
            Some("days"),
            "max_value",
            format!("Ensure this value is less than or equal to {MAX_DAYS}."),
        ));
    }
    Ok(days)
}

/// A day number as `YYYY-MM-DD`.
fn date(day: i64) -> String {
    jiff::Timestamp::from_second(day * 86_400)
        .map(|time| time.strftime("%Y-%m-%d").to_string())
        .unwrap_or_default()
}

/// `GET feature_flags/<id>/usage/?days=30`: the flag key's calls a day by response, over the last `days` UTC days
/// to today, with every day of the range in `dates` and a count for each in every series.
pub(super) async fn usage(
    _: CurrentUser,
    State(state): State<AppState>,
    Path((project, flag)): Path<(String, String)>,
    uri: Uri,
    RawQuery(query): RawQuery,
) -> Response {
    let days = match days(query.as_deref()) {
        Ok(days) => days,
        Err(invalid) => return refused(invalid),
    };
    let (project, flag) = match find(&state, &project, &flag, &uri).await {
        Ok(found) => found,
        Err(response) => return response,
    };
    let to = calls::day(crate::clock::now_ms());
    let from = to - days + 1;
    let rows = match day_rows(&state, &project, &flag.key, from, to).await {
        Ok(rows) => rows,
        Err(response) => return response,
    };
    let last = match last_call(&state, project.id, &flag.key).await {
        Ok(last) => last,
        Err(response) => return response,
    };
    let width = usize::try_from(days).unwrap_or_default();
    let mut series: BTreeMap<String, Vec<i64>> = BTreeMap::new();
    for (day, response, count) in rows {
        let at = usize::try_from(day - from).unwrap_or_default();
        if let Some(slot) = series
            .entry(response)
            .or_insert_with(|| vec![0; width])
            .get_mut(at)
        {
            *slot += count;
        }
    }
    let mut ranked: Vec<(String, Vec<i64>)> = series.into_iter().collect();
    ranked.sort_by(|(a, a_counts), (b, b_counts)| {
        let total = |counts: &Vec<i64>| counts.iter().sum::<i64>();
        total(b_counts).cmp(&total(a_counts)).then_with(|| a.cmp(b))
    });
    if ranked.len() > MAX_SERIES {
        let rest = ranked.split_off(MAX_SERIES - 1);
        let mut other = vec![0; width];
        for (_, counts) in rest {
            for (slot, count) in other.iter_mut().zip(counts) {
                *slot += count;
            }
        }
        if let Some((_, counts)) = ranked.iter_mut().find(|(response, _)| response == OTHER) {
            for (slot, count) in counts.iter_mut().zip(other) {
                *slot += count;
            }
        } else {
            ranked.push((OTHER.to_owned(), other));
        }
    }
    let total: i64 = ranked.iter().flat_map(|(_, counts)| counts).sum();
    Json(json!({
        "flag_key": flag.key,
        "days": days,
        "date_from": date(from),
        "date_to": date(to),
        "dates": (from..=to).map(date).collect::<Vec<_>>(),
        "total": total,
        "last_called_at": last.map(iso),
        "series": ranked
            .into_iter()
            .map(|(response, counts)| json!({
                "response": response,
                "total": counts.iter().sum::<i64>(),
                "counts": counts,
            }))
            .collect::<Vec<_>>(),
    }))
    .into_response()
}

/// `(day, response, count)` of the key's `flag_calls` rows from `from` to `to`, one key range of the table.
async fn day_rows(
    state: &AppState,
    project: &Project,
    key: &str,
    from: i64,
    to: i64,
) -> Result<Vec<(i64, String, i64)>, Response> {
    let mut binds = Binds::new(project.id);
    binds.text(key);
    binds.int(from);
    binds.int(to);
    let rows = binds
        .query(&state.db, DAYS, &[Type::I64, Type::String, Type::I64])
        .await
        .map_err(unavailable)?;
    Ok(rows
        .iter()
        .map(|row| (row.int(0), row.text(1), row.int(2)))
        .collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn days_are_bounded_as_drf_bounds_an_integer() {
        assert_eq!(days(None).unwrap(), DEFAULT_DAYS);
        assert_eq!(days(Some("days=1")).unwrap(), 1);
        assert_eq!(days(Some("days=365")).unwrap(), 365);
        assert_eq!(days(Some("days=0")).unwrap_err().code, "min_value");
        assert_eq!(days(Some("days=366")).unwrap_err().code, "max_value");
        assert_eq!(days(Some("days=x")).unwrap_err().code, "invalid");
        assert_eq!(date(0), "1970-01-01");
    }

    #[tokio::test]
    async fn every_read_is_a_key_range_of_its_table() {
        let db = crate::db::open("turso::memory:").await.unwrap();
        let project = uuid::Uuid::nil();
        let plan = |sql: &'static str, binds: Binds| {
            let db = db.clone();
            async move { binds.plan(&db, sql).await.join(" | ") }
        };
        let mut key = Binds::new(project);
        key.text("k");
        let last = plan(LAST_CALL, key).await;
        assert!(last.ends_with("(project_id=? AND flag_key=?)"), "{last}");
        let mut range = Binds::new(project);
        range.text("k");
        range.int(0);
        range.int(1);
        let days = plan(DAYS, range).await;
        assert!(
            days.ends_with("(project_id=? AND flag_key=? AND day>=? AND day<=?)"),
            "{days}"
        );
        let joined = plan(LAST_CALLS, Binds::new(project)).await;
        assert!(
            joined.ends_with("SEARCH c USING INDEX sqlite_autoindex_flag_last_calls_1 (project_id=? AND flag_key=?)"),
            "{joined}"
        );
    }
}
