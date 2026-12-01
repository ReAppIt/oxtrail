# Queries: `POST /api/projects/:id/query/`

Taken from PostHog's query endpoint (`posthog/api/query.py`), its trends runner
(`products/product_analytics/backend/hogql_queries/trends/`), its date helpers (`posthog/utils.py`,
`posthog/hogql_queries/utils/query_date_range.py`, `timestamp_utils.py`) and its MCP server (`services/mcp`), all MIT,
read on 2026-12-01. Oxtrail's code: `src/query/` (`dates.rs`, `filters.rs`, `trends.rs`).

## 1. The endpoint

- `POST /api/projects/{id}/query/`, and `/api/environments/{id}/query/`, which PostHog's MCP server still calls.
  `…/query/{kind}/` also works; the kind in the path must equal `query.kind`, or 400 `Query kind mismatch`.
- Signed in by session or by a personal API key (`Authorization: Bearer phx_…`).
- Body `{"query": {...}}`; `refresh` and the other `QueryRequest` fields are accepted and ignored: every query is
  computed now, never cached, and answered with 200.
- `query` is a `TrendsQuery`, or an `InsightVizNode` whose `source` is one (saved insights store that wrapper).
- Errors: 400 `{"type": "validation_error", "code": "invalid_input", "detail": "...", "attr": null}`, the shape the
  MCP server maps. `HogQLQuery` and every kind other than `TrendsQuery` answer 400 for now.

## 2. Dates (`dateRange`, `interval`)

Everything is UTC: projects have no timezone setting yet. Weeks start on Sunday.

- `interval`: `minute`, `hour`, `day` (default), `week`, `month`. `second`, `quarter` and `year` answer 400.
- A date is ISO 8601 (no offset means UTC; `2026-1-5` works too) or relative: the first match of
  `-?(number)?(h|d|w|m|q|y|s|M|H|D|W|Q|Y)(Start|End)?` anywhere in the text, subtracted from now: `h` hours, `d` days,
  `w` weeks, `m` months, `M` minutes, `s` seconds, `q` quarters, `y` years; upper-case kinds subtract nothing.
  `dStart`/`dEnd` snap to the day, `hStart`/`hEnd` to the hour, `mStart` to the 1st, `mEnd` to the 31st (clamped),
  `yStart` to 1 January, `wStart`/`wEnd` to the week, `qStart`/`qEnd` to the quarter. Text that matches nothing is now.
- `date_from`: absent is 7 days before today 00:00; `all` is the first matching event (not before 1980; a week ago
  without events). Unless `interval` is `minute` or `explicitDate` is set, it's truncated to the hour (a relative
  date in hours) or to the day.
- `date_to`: absent is now. Unless `explicitDate`: with `day`, `week` or `month` it becomes 23:59:59.999999 of its
  day; with `hour` or `minute`, a relative or absent `date_to` runs to the end of its hour or minute.
- Buckets run from the bucket holding `date_from` to the one holding `date_to`, inclusive, so `-7d` by day is
  8 buckets. Events count from the first bucket's start (from the start of `date_from`'s day for weeks and months),
  or from `date_from` itself with `explicitDate`, with a relative `date_from` by hour or minute, or `-24h`-style by day.
- At most 50,000 buckets, or 400.

## 3. Series

- `EventsNode` only (a series without `kind` is one): `event` (absent or null means all events, labelled
  `All events`), `custom_name`, `name`, `properties`, `math`, `math_property`, `math_property_type`.
  `ActionsNode` and the rest answer 400.
- `math`, per bucket:
  - `total` (default): events.
  - `dau`: distinct persons (an event without a person counts its distinct ID).
  - `weekly_active`/`monthly_active`: distinct persons with an event in the 7 or 30 days ending with the bucket's
    start (by day; by hour or minute for those intervals). Weekly by week or month, and monthly by month, are `dau`.
  - `unique_session`: distinct `$session_id`.
  - `sum`, `avg`, `min`, `max`, `median`, `p75`, `p90`, `p95`, `p99` of `math_property` (an event property, or a
    person property with `math_property_type: "person_properties"`): JSON numbers and text holding only a number;
    empty buckets are 0. Without `math_property`: 400 `The sum math type needs a property.` Percentiles interpolate
    linearly between the closest ranks.
- Query `properties` and the series' own are both applied.

## 4. Property filters

A list (all must match), or `{"type": "AND"|"OR", "values": [...]}` nested once or more. Each filter is
`{"key", "value", "operator", "type"}` with `type` `event` or `person` (the person's current properties; other types
answer 400). A missing or JSON-null property is "not set". Values compare as text; booleans as `true`/`false`.

| Operator | Matches |
|---|---|
| `exact`, `in` | the value is one of `value` (a scalar or a list) |
| `is_not`, `not_in` | not one of them, or not set |
| `icontains` / `not_icontains` | contains any of them, ignoring case / contains none, or not set |
| `regex` / `not_regex` | matches any / matches none, or not set |
| `starts_with`, `ends_with` | starts / ends with any of them |
| `gt`, `gte`, `lt`, `lte` | is a number compared with `value` |
| `is_set` / `is_not_set` | has a non-null value / hasn't |

Other operators answer 400. `filterTestAccounts` is accepted and filters nothing: there are no test-account filters yet.

## 5. Breakdowns

- `breakdownFilter.breakdowns: [{property, type}]` (up to 3; what the MCP server sends; `breakdown_value` is an array)
  or `breakdown` + `breakdown_type` (`breakdown_value` is a string). `type` is `event` or `person`.
- A value is the property as text, cut to 400 characters; missing or empty is `$$_posthog_breakdown_null_$$`.
- A value gets a row only if it had events. Rows run by total, highest first, then by value; any null value after them.
  The first `breakdown_limit` (default 25) keep their own row; the rest add up (min, max or average for those maths)
  into one `$$_posthog_breakdown_other_$$` row, last. `hasMore` is true when that row exists, even when
  `breakdown_hide_other_aggregation` drops it.
- `label` is the value (parts joined with `::`) for one series, `<event> - <value>` for several.

## 6. Displays and comparison

- `trendsFilter.display`: `BoldNumber`, `ActionsPie`, `ActionsDonut`, `ActionsProportionBar`, `ActionsBarValue`,
  `WorldMap`, `CalendarHeatmap` and `ActionsTable` answer one total per row (`aggregated_value`, by day): weekly and
  monthly actives there are the 7 or 30 days ending at `date_to`. `ActionsLineGraphCumulative` sums as it goes.
  `smoothingIntervals: n` averages each bucket with the n-1 before it, rounded down. Other displays are time series.
- `compareFilter.compare: true` adds a previous-period row after all current ones. The previous period has the
  same length and ends at `date_from` (times aligned to the current period); for `-7d`, `-14d`… by day without a
  relative `date_to`, PostHog starts it a day later, so the two share a day. `compare_to: "-1w"` (any relative
  date, from `date_from`) sets its start instead.

## 7. The response

```json
{"results": [{"data": [2, 1, 0], "labels": ["1-Jan-2026", "2-Jan-2026", "3-Jan-2026"],
  "days": ["2026-01-01", "2026-01-02", "2026-01-03"], "count": 3.0, "label": "$pageview",
  "order": 0, "custom_name": null}],
 "is_cached": false, "last_refresh": "…Z", "next_allowed_client_refresh": "…Z", "cache_target_age": "…Z",
 "cache_key": "cache_<project>_<sha256 of the query>", "timezone": "UTC", "hasMore": false, "hogql": null,
 "error": "", "timings": [], "modifiers": {},
 "resolved_date_range": {"date_from": "2026-01-01T00:00:00Z", "date_to": "2026-01-03T23:59:59.999999Z", "read_from": null},
 "resolved_compare_date_range": null, "action_names": {}, "query_metadata": null, "query_status": null,
 "calculation_trigger": null, "query_scan": null, "boxplot_data": null, "warnings": null,
 "used_data_warehouse_sources": null, "warehouse_suggestions": null}
```

- Rows: series in query order (`order` is the series' index); with comparison every current row comes first, each
  with `"compare": true, "compare_label": "current"|"previous"`. Without a breakdown, every series has exactly one
  row, zeros included.
- `data`: integers for counts, floats for property maths. `count`: their sum as a float, or the last value when
  cumulative. `custom_name`: `custom_name`, else `name` when it differs from `event`, else null.
- `days`: `2026-12-01`, or `2026-12-01 14:00:00` by hour or minute. `labels`: `1-Dec-2026` by day, `1-Dec 14:00` by
  hour or minute, `Dec 2026` by month, and by week the week clipped to the range: `1–7 Dec`, `29-Nov – 5-Dec`,
  `28-Dec-2025 – 3-Jan-2026` (en dashes), or one day as `1-Dec-2026`.
- Total displays: `{"data": [], "days": [], "count": 0, "aggregated_value": …, "label", …}`, no `labels`.
- `next_allowed_client_refresh`: +1 min by minute, +3 min by hour or for 7 days or less, else +15 min.
  `cache_target_age`: +5 min, 1 h, 6 h by minute, hour, day; +1 day by week or month.
- Not produced: `hogql` text, `query_metadata`, timings, and the `formatted_results` text PostHog adds for its MCP
  server (built in its proprietary `ee/`); the MCP server falls back to the raw results without it.
