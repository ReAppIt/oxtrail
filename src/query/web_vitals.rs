//! Adapted from PostHog's `products/web_analytics/backend/hogql_queries/web_vitals_path_breakdown.py` (MIT), see
//! THIRD_PARTY_NOTICES.md. `WebVitalsPathBreakdownQuery` over `$web_vitals` events (docs/compat/query.md §11).

use std::collections::BTreeMap;

use jiff::ZonedDateTime;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use toasty::stmt::Type;

use super::dates::Range;
use super::filters::{Sql, number_of_json, read_once, text_of_json};
use super::web::{WebQuery, bounds, periods, web_answer};
use super::{Answer, Failure, QueryError};

/// Paths each band lists at most.
const PATHS_PER_BAND: usize = 20;
const METRICS: [&str; 4] = ["INP", "LCP", "CLS", "FCP"];

#[derive(Debug, Deserialize)]
pub struct PathBreakdownQuery {
    pub percentile: String,
    pub metric: String,
    pub thresholds: (f64, f64),
    #[serde(rename = "minSamples", default)]
    pub min_samples: Option<u64>,
}

/// The percentile's quantile: `p75`, `p90` or `p99`.
fn quantile_of(percentile: &str) -> Result<f64, QueryError> {
    match percentile {
        "p75" => Ok(0.75),
        "p90" => Ok(0.9),
        "p99" => Ok(0.99),
        other => Err(QueryError::new(format!(
            "percentile must be p75, p90 or p99, not {other:?}."
        ))),
    }
}

/// Event and person filters apply, as in PostHog, and group filters, which PostHog drops; cohorts aren't supported
/// and the rest are dropped.
fn applicable(filters: &Value) -> Result<Value, QueryError> {
    let Value::Array(items) = filters else {
        return Ok(filters.clone());
    };
    let mut kept = Vec::new();
    for item in items {
        match item.get("type").and_then(Value::as_str).unwrap_or("event") {
            "event" | "person" | "group" => kept.push(item.clone()),
            "cohort" => return Err(QueryError::new("Cohort filters aren't supported yet.")),
            _ => {}
        }
    }
    Ok(Value::Array(kept))
}

/// A checked `WebVitalsPathBreakdownQuery`: its statement, and what turns the statement's rows into bands.
pub struct PathBreakdown {
    sql: Sql,
    statement: String,
    q: f64,
    thresholds: (f64, f64),
    min_samples: usize,
    range: Range,
    previous: Option<Range>,
}

impl PathBreakdown {
    /// Parses and checks `source` without the database, so a malformed query fails before it takes a turn.
    pub fn new(project: uuid::Uuid, source: &Value, now: &ZonedDateTime) -> Result<Self, Failure> {
        let breakdown: PathBreakdownQuery = super::parse(source)?;
        let mut web: WebQuery = super::parse(source)?;
        let q = quantile_of(&breakdown.percentile)?;
        if !METRICS.contains(&breakdown.metric.as_str()) {
            return Err(QueryError::new(format!(
                "metric must be INP, LCP, CLS or FCP, not {:?}.",
                breakdown.metric
            ))
            .into());
        }
        let (good, poor) = breakdown.thresholds;
        let min_samples = breakdown.min_samples.unwrap_or(1).max(1) as usize;
        web.properties = web.properties.as_ref().map(applicable).transpose()?;
        let (range, previous) = periods(&web, now)?;
        let mut spans = vec![bounds(&range)];
        spans.extend(previous.as_ref().map(bounds));

        let mut sql = Sql::new(project);
        let metric = format!("$web_vitals_{}_value", breakdown.metric);
        let read = read_once(&[
            &sql.property("event", "$pathname")?,
            &sql.property("event", &metric)?,
        ]);
        let [(path_json, true), (value_json, true)] = &read.outer[..] else {
            return Err(QueryError::new("Web vitals are read from event properties.").into());
        };
        let (path, value) = (text_of_json("t.path"), number_of_json("t.value"));
        let mut conditions = vec![
            "e.project_id = ?1".to_owned(),
            "e.event = '$web_vitals'".to_owned(),
        ];
        let periods: Vec<String> = spans
            .iter()
            .map(|(from, to)| {
                format!(
                    "(e.timestamp_ms >= {} AND e.timestamp_ms <= {})",
                    sql.binds.int(*from),
                    sql.binds.int(*to)
                )
            })
            .collect();
        conditions.push(format!("({})", periods.join(" OR ")));
        if let Some(filters) = &web.properties
            && let Some(condition) = sql.condition(filters)?
        {
            conditions.push(condition);
        }
        let person_join = if sql.person {
            " LEFT JOIN person_distinct_ids d ON d.project_id = e.project_id AND d.distinct_id = e.distinct_id \
         LEFT JOIN people p ON p.id = d.person_id"
        } else {
            ""
        };
        let statement = format!(
            "SELECT CAST({path} AS TEXT), CAST({value} AS REAL) FROM (SELECT {path_json} AS path, {value_json} AS value \
         FROM (SELECT {} FROM events e{person_join}{} WHERE {}) u) t \
         WHERE NULLIF({path}, '') IS NOT NULL AND {value} IS NOT NULL",
            read.inner.join(", "),
            sql.group_joins("e"),
            conditions.join(" AND ")
        );
        Ok(Self {
            sql,
            statement,
            q,
            thresholds: (good, poor),
            min_samples,
            range,
            previous,
        })
    }

    /// The metric's percentile per path over the period (both periods when comparing), in three bands.
    pub async fn run(self, db: &toasty::Db) -> Result<Answer, Failure> {
        let rows = self
            .sql
            .binds
            .query(db, &self.statement, &[Type::String, Type::F64])
            .await?;
        let mut samples: BTreeMap<String, Vec<f64>> = BTreeMap::new();
        for row in &rows {
            if let Some(value) = row.float(1) {
                samples.entry(row.text(0)).or_default().push(value);
            }
        }
        let results = json!([bands(samples, self.q, self.thresholds, self.min_samples)]);
        Ok(web_answer(
            &self.range,
            self.previous.as_ref(),
            results,
            Map::new(),
        ))
    }
}

/// `{good, needs_improvements, poor}`: each band's paths, worst first, at most 20.
fn bands(
    samples: BTreeMap<String, Vec<f64>>,
    q: f64,
    (good, poor): (f64, f64),
    min_samples: usize,
) -> Value {
    let mut rows: Vec<(String, f64, usize)> = samples
        .into_iter()
        .filter(|(_, values)| values.len() >= min_samples)
        .map(|(path, values)| {
            let count = values.len();
            (path, super::trends::quantile(values, q), count)
        })
        .filter(|(_, value, _)| *value >= 0.0)
        .collect();
    rows.sort_by(|a, b| b.1.total_cmp(&a.1).then_with(|| a.0.cmp(&b.0)));
    let mut bands: [Vec<Value>; 3] = Default::default();
    for (path, value, count) in rows {
        let band = if value <= good {
            0
        } else if value <= poor {
            1
        } else {
            2
        };
        if bands[band].len() < PATHS_PER_BAND {
            bands[band].push(json!({ "path": path, "value": value, "count": count }));
        }
    }
    let [good, needs_improvements, poor] = bands;
    json!({ "good": good, "needs_improvements": needs_improvements, "poor": poor })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bands_split_at_both_thresholds_worst_first() {
        let mut samples = BTreeMap::new();
        for (path, value) in [("/a", 200.0), ("/b", 500.0), ("/c", 501.0), ("/d", 199.0)] {
            samples.insert(path.to_owned(), vec![value]);
        }
        samples.insert("/e".to_owned(), vec![10.0, 20.0]);
        let bands = bands(samples.clone(), 0.75, (200.0, 500.0), 1);
        assert_eq!(
            bands,
            json!({
                "good": [
                    {"path": "/a", "value": 200.0, "count": 1},
                    {"path": "/d", "value": 199.0, "count": 1},
                    {"path": "/e", "value": 17.5, "count": 2},
                ],
                "needs_improvements": [{"path": "/b", "value": 500.0, "count": 1}],
                "poor": [{"path": "/c", "value": 501.0, "count": 1}],
            })
        );
        let only_e = bands_paths(&super::bands(samples, 0.75, (200.0, 500.0), 2));
        assert_eq!(only_e, vec!["/e"]);
    }

    fn bands_paths(bands: &Value) -> Vec<String> {
        ["good", "needs_improvements", "poor"]
            .iter()
            .flat_map(|band| bands[band].as_array().cloned().unwrap_or_default())
            .map(|item| item["path"].as_str().unwrap_or_default().to_owned())
            .collect()
    }

    #[test]
    fn a_band_lists_twenty_paths_and_ties_go_by_path() {
        let samples: BTreeMap<String, Vec<f64>> = (0..25)
            .map(|at| (format!("/{at:02}"), vec![if at < 2 { 900.0 } else { 50.0 }]))
            .collect();
        let bands = bands(samples, 0.9, (100.0, 800.0), 1);
        assert_eq!(bands["poor"].as_array().unwrap().len(), 2);
        let good = bands["good"].as_array().unwrap();
        assert_eq!(good.len(), 20);
        assert_eq!(good[0]["path"], "/02");
        assert_eq!(good[19]["path"], "/21");
    }

    #[test]
    fn p90_of_eight_values_interpolates_as_posthog() {
        let values: Vec<f64> = (1..=8).map(|n| f64::from(n) * 50.0).collect();
        assert_eq!(crate::query::trends::quantile(values, 0.9), 365.0);
    }
}
