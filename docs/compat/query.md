# Queries: `POST /api/projects/:id/query/`

Taken from PostHog's query endpoint (`posthog/api/query.py`), its trends runner
(`products/product_analytics/backend/hogql_queries/trends/`), its date helpers (`posthog/utils.py`,
`posthog/hogql_queries/utils/query_date_range.py`, `timestamp_utils.py`) and its MCP server (`services/mcp`), all MIT,
read on 2026-12-01. Oxtrail's code: `src/query/` (`dates.rs`, `filters.rs`, `trends.rs`, `lifecycle.rs`,
`stickiness.rs`). Checked with PostHog's MCP server in `tests/mcp`.

## 1. The endpoint

- `POST /api/projects/{id}/query/`, and `/api/environments/{id}/query/`, which PostHog's MCP server still calls.
  `…/query/{kind}/` also works; the kind in the path must equal `query.kind`, or 400 `Query kind mismatch`.
- Signed in by session or by a personal API key (`Authorization: Bearer phx_…`).
- Body `{"query": {...}}`; `refresh` and the other `QueryRequest` fields are accepted and ignored: every query is
  computed now, never cached, and answered with 200.
- `query` is a `TrendsQuery` (§2 to §6), `FunnelsQuery` (§8), `RetentionQuery` (§9), `LifecycleQuery` (§14),
  `StickinessQuery` (§15), `WebOverviewQuery` or `WebStatsTableQuery` (§10), `WebVitalsQuery` or
  `WebVitalsPathBreakdownQuery` (§11), a `RecordingsQuery` ([replay.md](replay.md) §5), or an `InsightVizNode` whose
  `source` is one (saved insights store that wrapper).
- Errors: 400 `{"type": "validation_error", "code": "invalid_input", "detail": "...", "attr": null}`, the shape the
  MCP server maps. `HogQLQuery` and every other kind answer 400 for now. §12 lists the bounds past which a query
  answers 400; §13 the 429 of a query that found too many others running.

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
  - `unique_session`: distinct `$session_id` by its text, as PostHog counts its non-null text column: a missing or
    `""` id is one session (the empty one), and `5` and `"5"` are one. Deviation: a JSON `null` id is the empty
    session too, where PostHog's column holds the text `null`, one more session. Other ids that aren't text are named
    as Turso's `CAST(json_extract(…) AS TEXT)` names them, on both tables, which changes only which ids are one
    session: `true` and `false` are `1` and `0` (one session with `1` and `"1"`; PostHog's column holds `true` and
    `false`), a number Turso keeps as a real has its text (`1e21` is `1.0e+21`), and an object or list is its JSON
    without spaces.
  - `unique_group` with `math_group_type_index`: distinct groups of that type ([groups.md](groups.md)); without the
    index a 400. `dau`, `weekly_active` and `monthly_active` with `math_group_type_index` count groups the same way.
    Events without a group of the type are left out.
  - `sum`, `avg`, `min`, `max`, `median`, `p75`, `p90`, `p95`, `p99` of `math_property` (an event property, or a
    person property with `math_property_type: "person_properties"`): JSON numbers and text holding only a number;
    empty buckets are 0. Without `math_property`: 400 `The sum math type needs a property.` Percentiles interpolate
    linearly between the closest ranks.
- Query `properties` and the series' own are both applied.
- A `$pageview` or `$screen` series with `total`, `dau`, `weekly_active`, `monthly_active` or `unique_session`, unless
  `math_group_type_index` makes it count groups, that reads event properties (`unique_session`, an event-property
  filter or breakdown) is read from `web_views` (§10) when those filters and breakdowns are all on its columns, and
  gives the answer the events give, with two exceptions: there a `$session_id` over 200 bytes is the empty session,
  and a filter compares a value's first 2 KiB. `gt`, `gte`, `lt` and `lte` filters, and filters on `$pathname` that
  tell `""` from not set, read the events. While a fill adds rows to `web_views` (§10), every series reads the events.

## 4. Property filters

A list (all must match), or `{"type": "AND"|"OR", "values": [...]}` groups nested at most 4 deep (a list or group
inside 4 others answers 400; §12 has every bound on filters). Each filter is
`{"key", "value", "operator", "type"}` with `type` `event`, `person` (the person's current properties) or `group`
with `group_type_index` (the current properties of the event's group of that type; `$group_key` is its key); other
types answer 400. A missing or JSON-null property is "not set". Values compare as text; booleans as `true`/`false`.

| Operator | Matches |
|---|---|
| `exact`, `in` | the value is one of `value` (a scalar or a list) |
| `is_not`, `not_in` | not one of them, or not set |
| `icontains` / `not_icontains` | contains any of them, ignoring case / contains none, or not set |
| `regex` / `not_regex` | matches any / matches none, or not set |
| `starts_with`, `ends_with` | starts / ends with any of them |
| `gt`, `gte`, `lt`, `lte` | is a number compared with `value` |
| `is_set` / `is_not_set` | has a non-null value / hasn't |

A pattern filter without patterns (`"value": []`, `null` or missing) matches every row, as in PostHog, except that
PostHog writes an empty list into its `ILIKE` pattern as `[]`: `icontains` with `[]` matches values that contain the
text `[]`, and `not_icontains` the others and those not set. Deviation: PostHog also matches every row with `exact`,
`is_not`, `in`, `not_in`, `gt`, `gte`, `lt` or `lte` and `[]` or no value; Oxtrail reads `exact` and `in` without a
value as not set, `is_not` and `not_in` as set, and refuses the comparisons.

Other operators answer 400. `filterTestAccounts` is accepted and filters nothing: there are no test-account filters yet.
Deviation: a `regex` or `not_regex` pattern over 1 KiB (1,024 bytes), or patterns over 4 KiB (4,096 bytes) together
in one request's filters (one query's, for each insight a dashboard computes), are refused wherever filters are taken,
with the route's own 400 (queries, the events list, logs, recordings and their console filters) or a saved insight's
`query_status` error, since Turso compiles each pattern again for every row it tests; PostHog takes any length RE2
compiles. A pattern that doesn't compile is refused the same way with PostHog's `Invalid regular expression: '…'`, but
Oxtrail compiles it with Rust's `regex`, as Turso does, not RE2, so a few compile in only one of them: `a{1001}` and
`\<` in Rust's only, `\C`, `\Q…\E` and `[[]` in RE2's only. On a column of `web_views` (§10), a pattern is tested
once per distinct value of the range instead of once per row.

Deviation: each value of a `regex`, `not_regex`, `icontains` or `not_icontains` filter is one test of every row the
filter reads, and one request makes at most 100 tests of a row (§12): a filter counts once for each trends series or
funnel step and exclusion it applies to (the query's own `properties` once for each), retention's query `properties`
twice. PostHog has no such bound; its editor sends one value per filter. A filter's patterns are tested as one
alternation, `(?:a)|(?:b)`, when each compiles alone and the alternation does (a pattern with the `x` flag stays
alone), and `icontains` lowers its values once; both match exactly where the filter did before.

## 5. Breakdowns

- `breakdownFilter.breakdowns: [{property, type}]` (up to 3; what the MCP server sends; `breakdown_value` is an array)
  or `breakdown` + `breakdown_type` (`breakdown_value` is a string). `type` is `event`, `person` or `group`, with the
  item's `group_type_index` or `breakdown_group_type_index` naming the group type.
- A value is the property as text, cut to 400 characters (PostHog's `BREAKDOWN_VALUE_MAX_LENGTH`, cut by
  `leftUTF8`), so a series read from `web_views`, which keeps 2 KiB, shows the same; missing or empty is
  `$$_posthog_breakdown_null_$$`.
- A value gets a row only if it had events. Rows run by total, highest first, then by value; any null value after them.
  The first `breakdown_limit` (default 25, at most 10,000; PostHog's editor offers 1 to 1,000) keep their own row; the
  rest add up (min, max or average for those maths)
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
  date, from `date_from`) sets its start instead. `display: "Metric"` compares too, unless `metricShowChange` is
  false, `metricSummary` is `latest` or `date_from` is `all`.
- Formulas: `trendsFilter.formulaNodes` (`[{formula, custom_name}]`), else one node per `formulas`, else `formula`.
  The letters `A` to `Z` (either case) are the series in query order, and a formula is arithmetic between them as
  Python reads it: `+ - * / % **`, unary `+` and `-`, brackets, and number literals (`2`, `0.5`, `1_000`, `1e3`,
  `0x10`). Whole numbers stay whole except through `/`, `%` takes the divisor's sign, and a division or `%` by zero, or
  zero to a negative power, is 0. Anything else answers 400 with PostHog's message: another letter (`Formula references
  series C, but only 2 series are defined (A, B)`), a function (`… not SUM(). …`), `//`, `@`, bit operators, `~`,
  comparisons, `and`, `or`, `not`, strings and other constants, lists and the like; so does a formula that isn't one
  Python expression (an error inside PostHog). As in PostHog, a formula is only checked when it computes a row, so a
  breakdown without values answers `[]`. Deviations, against PostHog's own `formula_ast.py` and `apply_formula`: a
  whole number past 64 bits is sent as a float (`10**20` is `1e+20`, not `100000000000000000000`); an infinite or NaN
  result is `null` and sorts lowest, where PostHog sorts infinity first; `(-1)**0.5` is `null` where PostHog answers
  500; breakdown values sort without PostHog's Unicode normalisation and case folding, and sums lack Python's
  compensated `sum`, which can change an order; and 8 of PostHog's refusal messages for text that isn't arithmetic
  differ (`await`, `yield`, `A,`, `*A`, `A;B`, a newline, `" "`, `#`), all refused there too.
- A formula's rows replace the series' rows, formula by formula (`order` is its index). Each is series A's row with
  `data` the formula per bucket, `count` the formula over each series' sum of `data` (a float), `label` its
  `custom_name` or `Formula (<formula>)`, and `custom_name` its own or null; with a total display, `aggregated_value`
  is the formula over the series' totals (a float), `data` null and `count` 0. With a breakdown, a formula has a row
  per value of any series, a series without it counting zeros (the row is then PostHog's stand-in: `aggregated_value:
  0`, `compare_label` null without comparison, and `days` and `labels` of a series that has it), sorted highest first
  by Other last and the null value before it, then `aggregated_value` (else the sum of `data`), `count`, `data` and
  the value. With comparison, a formula's current rows come before its previous ones, each by `count`, highest first.
  With a breakdown and two or more series, the series share their top `breakdown_limit` values, ranked by the events
  each series matches (as `total`, over a weekly or monthly active window) summed across series, so no series puts into
  Other a value another shows; every row then has `breakdown_event_count`, and an Other row
  `breakdown_other_values_count`. `breakdown_hide_other_aggregation` drops a formula's Other rows; `hasMore` says one
  existed.
- The dashboard's Trends page takes formulas too: written with the letters it shows beside the series, each with an
  optional name, sent as `formulaNodes` and kept in the page's address and in a saved insight. It checks nothing
  itself: a formula this server refuses shows the 400's message beside the formula last changed, and the last answer
  stays on screen until the query is fixed.
- Other `trendsFilter` fields are read for drawing only and accepted. Two that change numbers in PostHog are not
  implemented: the `Metric` display's `count` over the whole range (PostHog computes it as `BoldNumber` for formulas
  and for maths that don't add up; here it is the sum of `data`), and the `BoxPlot` and `SlopeGraph` displays, which
  are time series here, with `boxplot_data` null.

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

- Rows: series in query order (`order` is the series' index; formulas, §6); with comparison every current row
  comes first, each with `"compare": true, "compare_label": "current"|"previous"`. Without a breakdown, every series
  has exactly one row, zeros included.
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

## 8. `FunnelsQuery`

Taken from PostHog's funnel runner (`…/hogql_queries/funnels/`) and its matching code (`funnel-udf/`, Rust, MIT).

- `series`: 2 to 32 steps, `EventsNode` only (`event` null matches any event; `custom_name` and `properties` per
  step). `dateRange`, `interval` (only rounds `date_to`) and `properties` as for trends.
  `aggregation_group_type_index` makes the actor the event's group of that type, leaving out events without one;
  it takes precedence over `funnelAggregateByHogQL`.
- `funnelsFilter`: `funnelOrderType` `ordered` (default), `strict` or `unordered`; `funnelWindowInterval` (default 14;
  0 means 14) of `funnelWindowIntervalUnit` (`second` to `month`, a month being 31 days; default `day`);
  `exclusions` `[{event, properties, funnelFromStep, funnelToStep}]` (at most 32; 0-based, `from < to`, the whole
  funnel when unordered); `funnelAggregateByHogQL` null or `person_id` (persons) or `properties.$session_id` (sessions);
  `breakdownAttributionType` `first_touch` (default) or `last_touch`; `funnelVizType` `steps` (default, `flow` too)
  or `time_to_convert` with `funnelFromStep`, `funnelToStep`, `binCount`. Other values answer 400.
- Every step's event must fall in the date range. Ordered: each first-step event opens an attempt; a later step
  advances the newest attempt that reached the step before, within the window of its first step (inclusive); one
  event never fills two steps of one attempt. An actor counts at every step up to the furthest any attempt reached;
  conversion times come from the attempt that first got that far. Strict: any of the actor's events in range that
  isn't the next step breaks the attempt. Unordered: the most distinct steps seen within one window, any order;
  step `k` is "completed k+1 steps". An exclusion event between an attempt's `from` and `to` steps, within its
  window, spoils that attempt; an actor whose furthest attempt is spoiled leaves the funnel.
- An ordered or unordered funnel of persons whose steps and exclusions all name an event reads a `$pageview` or
  `$screen` step from `web_views` (§10) when its events would be read with their JSON (a breakdown or an event
  property filter) and that table holds all of it, by §3's rules; other events still come from the events. The answer
  is the same, except that a filter compares a value's first 2 KiB; a breakdown value the table may have cut is read
  from its event. Strict, group and session funnels, and every funnel while a fill adds rows, read only the events.
- Breakdowns: the single form only (`breakdown`, a property name or a list of them, and `breakdown_type` `event`,
  `person`, or `group` with `breakdown_group_type_index`; at most 3 properties); `breakdowns` is ignored, as PostHog does. A value is a list of texts, `""` when missing, attributed
  from the actor's first (or last) event carrying one. Groups rank by the last step's count, then the one before,
  and so on; past `breakdown_limit` (25, at most 10,000) they add up into `["Other"]`, ranked with the rest.
- `results`, steps: `[{"name", "custom_name", "order", "people": [], "count", "average_conversion_time",
  "median_conversion_time"}]`, `name` the event (null for any event, `Completed 2 steps` when unordered),
  `custom_name` without a fallback. Times in seconds, `null` on the first step; zero-second conversions are left out.
  With a breakdown: a list of such lists, each step also carrying `breakdown` and `breakdown_value` (the list).
  Nobody entered: `[]`.
- `time_to_convert`: `{"average_conversion_time", "bins": [[start_seconds, actors], …], "median_conversion_time"}`
  over the actors who reached `funnelToStep`: `binCount` bins (1 to 90), else the cube root of the actors (1 to
  60), of a whole number of seconds each (60 when all are equal), plus one more.
- Envelope: no `hasMore`, `action_names` or `boxplot_data`; `error` null; `total_median_conversion_time` over
  everyone who finished.

## 9. `RetentionQuery`

Taken from PostHog's retention runner (`…/hogql_queries/retention/`).

- `retentionFilter`: `targetEntity` and `returningEntity` `{id, type: "events", properties}` (`id` the event, null for
  any; default `$pageview`; actions answer 400), `retentionType` `retention_recurring` (default),
  `retention_first_time` or `retention_first_ever_occurrence`, `period` `Hour`, `Day` (default), `Week` or `Month`,
  `totalIntervals` (default 8, at most 100), `cumulative`. Aggregations, minimum occurrences, 24-hour windows and
  custom brackets answer 400.
- `aggregation_group_type_index` makes the actor the event's group of that type; events without one count on
  neither side.
- Cohorts: from the start of the period holding `date_from` (absent: `totalIntervals` periods before the end) to
  the end of the period holding `date_to` (exclusive), one per period. Events count in that span.
- Recurring: an actor is in every cohort whose period has one of its start events. First time: only in the
  cohort of its first start event ever, if that falls in the span; first-ever occurrence takes the first start
  event ignoring its filters, kept only if it matches them. Each actor counts at offset 0, and at offset `k` when it
  has a return event `k` periods later (never in the cohort's own period); cumulative also counts every offset
  before its last return.
- Breakdowns: the first one, event, person or group; a missing value is `""`. Values rank as PostHog ranks them, by
  their actors at offset 0 summed over the cohorts, most first, then by value; values past `breakdown_limit` (25, at
  most 10,000) add up into `$$_posthog_breakdown_other_$$`, last. The ranking is computed in the statement, so only
  the kept values and Other are read.
- A `$pageview` or `$screen` target or return entity is read from `web_views` (§10) when its events would be read
  with their JSON (a breakdown or an event property filter) and that table holds all of it, by §3's rules. The answer
  is the same, except that a filter compares a value's first 2 KiB; a breakdown value the table may have cut is read
  from its event. Group retention, and every retention while a fill adds rows, read only the events.
- `results`: one row per cohort, empty ones included: `{"breakdown_value": null, "date": "2026-11-28T00:00:00Z",
  "label": "Day 0", "values": [{"aggregation_value": null, "count": 2.0, "label": "Day 0"}, …]}`, `totalIntervals`
  values each, counts as floats. With a breakdown, a block of rows per value.
- Envelope: as funnels without `total_median_conversion_time`; `resolved_date_range` is the cohorts' span.

## 10. Web analytics: `WebOverviewQuery` and `WebStatsTableQuery`

Taken from PostHog's web analytics runners (`products/web_analytics/backend/hogql_queries/`) and its sessions table
(`posthog/hogql/database/schema/sessions_v2.py`).

- Sessions: like PostHog, Oxtrail keeps a sessions table, `web_sessions`, and a table of the `$pageview` and `$screen`
  events, `web_views`, which the writer fills as it stores events. A session is every event with its `$session_id`
  (one over 200 bytes counts as none). Start and end are its first and last event of any kind, the smaller uuid first
  within a millisecond; duration the whole seconds between them. A session with no `$pageview` is neither a bounce nor
  not; otherwise it bounced unless it had more than one `$pageview`, any `$autocapture`, or lasted 10 seconds. Its entry
  and exit values come from its first and last event. A visitor is a person (or a distinct ID without one).
- A session spans all its events wherever they fall: one that began more than a day before the range began then.
  Versions before these tables read only a day past each end of the range, so they could count it as beginning later.
- The tables keep text as filters read it, at most its first 2 KiB, which is also what they show; a path from
  `$current_url` is cut after it is taken from the URL, so it is the same as that `$pathname`. Filters on
  `$pathname`, `$host`, `$referring_domain`, `utm_source`, `utm_medium`, `utm_campaign`, `$browser`, `$os`,
  `$device_type`, `$geoip_country_code`, `$browser_language` and `$screen_name` read the stored text; a path taken
  from `$current_url` (or sent as `$pathname: ""`) counts as `$pathname` not set, though `Page` shows it.
- The first start of a version with these tables fills them from the stored events (README, Operations), and so does
  the writer, without a restart, once it stored events whose rows failed; a fill that fails is tried again every
  minute. Until it is done both queries answer 503 (a query that isn't valid still answers its 400) with `code`
  `web_analytics_rebuilding`, a `detail` saying what share of stored events is read, and `Retry-After: 10`;
  everything else answers meanwhile, and the dashboard's web page says so and asks again.
- Both take `properties` (applied to the `$pageview` and `$screen` events counted), `dateRange` (with
  `excludeIncompletePeriods`: the range ends with the last whole bucket, which PostHog's MCP server sets when
  comparing), `interval` (only rounds `date_to`) and `compareFilter`. `conversionGoal` answers 400.
- `WebOverviewQuery`: of the sessions that **began** in the period and had a view in it, `results` are exactly
  `[{key: "visitors", kind: "unit"}, {"views", "unit"}, {"sessions", "unit"}, {"session duration", "duration_s"},
  {"bounce rate", "percentage"}]`, each with `value` and `previous` (floats, null when not comparing or nothing to
  average), `changeFromPreviousPct` (`round(100 × (value − previous) / previous)`, halves to even) and
  `isIncreaseBad` (true for bounce rate only). Bounce rate is ×100.
- `WebStatsTableQuery`: `breakdownBy` `Page` (`$pathname`, else the path of `$current_url`), `InitialPage`,
  `ExitPage`, `ScreenName`, `InitialReferringDomain`, `InitialUTMSource|Medium|Campaign|Term|Content`, `Browser`,
  `OS`, `DeviceType`, `Country` (`$geoip_country_code`, which events have only with `OXTRAIL_GEOIP_DB`, intake.md §9) or
  `Language` (before the `-`); others, `Region` and `City` among them, answer 400. Page-like
  and screen rows without a value are dropped, the rest kept as `null`. `columns` are
  `context.columns.breakdown_value`, `visitors`, (`sessions` with `includeTrafficMetrics`), `views`, (`bounce_rate`
  with `includeBounceRate`, a fraction), `ui_fill_fraction` (the sort column's share), `cross_sell` (always `""`).
  Metric cells are `[current, previous]`, `previous` null unless comparing. Without comparison every view in the
  period counts; when comparing, views split by when their session began. A page's bounce rate is that of the
  sessions that entered on it. Rows sort by `orderBy` (`Visitors` by default, `Views`, `BounceRate`; `DESC` by
  default), then visitors, views and value; `limit` (100, at most 50,000) and `offset` page them, with `hasMore`,
  `limit`, `offset` and `types` in the answer.
- Envelope: also `dateFrom`, `dateTo` (`2026-12-01 00:00:00`), `samplingRate` null, `preComputeStrategy` `live`.

## 11. Web vitals: `WebVitalsQuery` and `WebVitalsPathBreakdownQuery`

Taken from PostHog's web vitals runners (`products/web_analytics/backend/hogql_queries/web_vitals_*.py`), its query
schema and the web analytics scene (`frontend/src/scenes/web-analytics/webAnalyticsLogic.tsx`).

- posthog-js sends them as `$web_vitals` events once a project turns them on (Settings, or `PATCH`
  `autocapture_web_vitals_opt_in` and `autocapture_web_vitals_allowed_metrics`, see [intake.md](intake.md) §4):
  `$web_vitals_<M>_value` per metric `LCP`, `CLS`, `FCP`, `INP` (milliseconds, CLS unitless), stored as any event.
- `WebVitalsQuery` runs its `source`, a `TrendsQuery` (the tab sends one `$web_vitals` series per metric with
  `math` `p75`, `p90` or `p99` of `$web_vitals_<M>_value`), and answers exactly that query's response, as PostHog
  does without its precomputed tables. Any other `source` answers 400.
- `WebVitalsPathBreakdownQuery` (`percentile`, `metric`, `thresholds: [good, poor]`, `minSamples`, `dateRange`,
  `compareFilter`, `properties`): per `$pathname` (empty or missing paths are left out), the percentile of the metric
  over the period, and the previous one too when comparing, with linear interpolation (§3). Only `event` and `person`
  filters apply; other filter types are dropped as in PostHog, and `cohort` answers 400. A path needs `minSamples`
  values (1 when unset) and a value of 0 or more. `results` is `[{"good", "needs_improvements", "poor"}]`, each a list
  of `{path, value, count}` with `value <= good` good, `value <= poor` needing improvement, the rest poor, sorted worst
  first then by path, at most 20 per band. `doPathCleaning` and `useWebAnalyticsPrecompute` are accepted and change
  nothing (Oxtrail has no path cleaning rules). The envelope adds `preComputeStrategy: "live"` and
  `preComputeIneligibleReason: null`, as §10.

## 12. Limits

Oxtrail's own bounds, so that one request can't overflow the server's stack, hold it for long or answer hundreds
of megabytes. Past a bound the request answers 400 (§1) with a `detail` naming the number and the bound, or a
saved insight gets that text as its `query_status` error. Property filters are counted wherever they are taken:
queries, the events list, logs' `filterGroup` and the recordings list (`properties`, `events`, `console_log_filters`,
`having_predicates`).

| What | At most | Section |
|---|---|---|
| Values one property filter compares with | 100 | §4 |
| Property filters in one request's lists and groups | 200 | §4 |
| Values in all of one request's property filters | 1,000 | §4 |
| Pattern tests of a row: `regex`, `not_regex`, `icontains`, `not_icontains` values, once per series or step they apply to | 100 | §4 |
| Property groups nested in one another | 4 deep | §4 |
| A `regex` / `not_regex` pattern; all of one request's | 1 KiB; 4 KiB | §4 |
| Trends series | 50 | §3 |
| Trends formulas (`formulaNodes`, `formulas`) | 50 | §6 |
| One formula: bytes; nested brackets and operators; numbers, letters and operators | 1,024; 100; 256 | §6 |
| Buckets of one period | 50,000 | §2 |
| Breakdown properties (trends `breakdowns`, funnels `breakdown`) | 3 | §5, §8 |
| `breakdown_limit` (trends, funnels, retention) | 10,000 | §5, §8, §9 |
| Breakdown values × buckets of one trends series, counted in the statement before a value is read | 10,000,000 | §5 |
| Numbers in one trends answer: rows (series, formulas, breakdown values kept, Other, previous period) × buckets | 1,000,000 | §6 |
| Rows in one answer: trends and formula rows, retention rows (breakdown values × cohorts), funnel steps × breakdown values | 100,000 | §6, §8, §9 |
| Funnel steps; exclusions | 32; 32 | §8 |
| Retention intervals; cohorts | 100; 10,000 | §9 |
| Counts in one retention answer: breakdown values kept and Other × cohorts × intervals | 250,000 | §9 |
| Lifecycle series; stickiness series | 50; 50 | §14, §15 |
| Lifecycle periods; stickiness intervals of one range | 50,000; 50,000 | §14, §15 |
| Numbers in one lifecycle answer (4 × periods) or stickiness answer (rows × intervals) | 1,000,000 | §14, §15 |
| Stickiness `intervalCount`; criteria `value`; `daysOfWeek` values | 1 to 365; 1 to 1,000,000; 1 to 7 | §15 |
| (actor, period) pairs one lifecycle or stickiness statement holds, counted before they are walked | 5,000,000 | §14, §15 |
| Web statistics rows (`limit`, cut to it, not refused) | 50,000 | §10 |
| Recordings `events` and `actions` together; event and group property filters; `session_ids`; `distinct_ids` | 32; 32; 1,000; 1,000 | [replay.md](replay.md) §4.1 |
| Logs `severityLevels`; `serviceNames` | 1,000; 1,000 | [logs.md](logs.md) §2 |
| Surveys: questions, choices, texts, a survey's size, surveys per project, result pages and ranges | see table | [surveys.md](surveys.md) §7 |
| Error tracking: ids of a merge, split or bulk change, fingerprints, issue texts, the issue queries' filters, words and pages | see table | [errors.md](errors.md) §8 |
| Error tracking: uploaded dSYMs and the Apple frames one event resolves | see table | [errors.md](errors.md) §7 |
| Annotations: a note, an emoji, live annotations a project, the list's `limit` and `search` | see table | [annotations.md](annotations.md) §5 |

A funnel's `time_to_convert` answer has at most 91 bins, and a web overview five numbers.

Feature flags have their own bounds, at write time and on `/flags`: [flags.md](flags.md) §9.

**One request's answers together.** A dashboard with `refresh`, `run_insights` and the insights list with `refresh`
compute their insights one after another, and all the answers one request computes hold at most the numbers, rows
and retention counts above together. An insight whose answer would pass what is left fails as a failed saved insight
does (200, `result: null`, and `query_status.error_message` `This request's answers would hold 1000001 numbers in
all; one request can hold at most 1000000. …`, which the portal shows on the tile); the insights after it are still
computed if they fit. The insights list computes only the page `limit` and `offset` ask for. So one request's
answers together are no larger than one answer can be, however many insights it computes.

## 13. Queries at once

No read runs on the server's async workers: each one first hands its worker to a new thread. Writes take turns, one
at a time, and run in place, so they hold one worker at most, and none when the server has only one. `/_health`,
intake and every other request keep a worker however many statements run. Two bounds keep the rest in order.

**Turns.** Every kind but `RecordingsQuery` takes one of `OXTRAIL_CONCURRENT_QUERIES` turns before its statements run,
through `/query/` and through saved insights and dashboards (`refresh`, `run_insights`). Each turn is held by the
query's statements, not by the request, so a query whose client went away keeps its turn until its statement ends
(Turso can't stop a statement yet). Nothing else takes a turn: the events list, persons, logs and their live tail,
error tracking, recordings, definitions and all of intake never wait for one.

**Statement slots.** Every statement a request runs for a query its user shapes takes one of a slot per core: every
kind above, the events list, persons, logs, error tracking, recordings, groups, taxonomy, and the surveys list and
results. That is half of the connection pool (two connections per core); the other half stays free for what is light
by construction: `/_health`, signing in, intake (the running surveys of remote config included), lookups by id, and
the writer and its fills. A statement waits in order for its slot,
without a time limit and without a connection; a request whose client goes away while it waits leaves the line, and
a statement that has started keeps its slot until it ends. Turns are taken first, so heavy queries hold at most
`OXTRAIL_CONCURRENT_QUERIES` slots and the rest stay open for the lists.

- **How many turns.** Unset, half the cores and at most one per GiB of memory (the container's limit when it has
  one), at least 1: 5 on 10 cores and 7.65 GiB. Set it to a whole number from 1 to 1024, and keep it at most half
  the cores: above that, insight queries can hold every statement slot and the lists wait behind them (at 10 on 10
  cores, an events list waited 31 s beside ten slow trends).
- **The rest wait in order** for a turn, each at most 30 s. A query whose client goes away while it waits leaves
  the line. The insights one request computes (a dashboard with `refresh`, `run_insights`, an insights list with
  `refresh`) share that one wait, 30 s from when the first of them asked for a turn: past it, the rest wait no
  longer, each taking a turn only if one is free at once and otherwise answering `rate_limited`; once one of them
  found no turn, the rest answer `rate_limited` without asking. Those that got turns keep their results. They run
  one after another, so the request holds one turn at a time.
- **Checked first.** A trends, funnels, retention, lifecycle, stickiness or web analytics query is parsed and its
  bounds checked before it waits for a turn, so a malformed one answers 400 at once, even when every turn is taken.
- **Past the wait**, PostHog's answer to a team over its query concurrency limit (`posthog/api/query.py`): 429,
  `Retry-After: 5`, and

  ```json
  {"type": "throttled_error", "code": "throttled", "detail": "Too many queries are running right now — please try again in a moment. Expected available in 5 seconds.", "attr": null}
  ```

  PostHog's MCP server retries a 429 after `Retry-After`, three times within 30 s of waiting, then gives the agent
  the error. A saved insight or dashboard tile answers 200 with `result: null`, `last_refresh` now and
  `query_status: {error: true, error_message: <the detail above>, error_code: "rate_limited"}`, as PostHog degrades a
  tile in place (its `error_message` there is the marker `concurrency_limit_exceeded`). posthog-js never sends
  `/query/`, and the CLI sends only `HogQLQuery` and `HogQLMetadata`, which answer 400 first.


## 14. `LifecycleQuery`

Taken from PostHog's lifecycle runner (`products/product_analytics/backend/hogql_queries/lifecycle/`).

- `series`: 1 to 50 `EventsNode`s, `event` null for all events, with `custom_name` and `properties`; their `math` is
  ignored, as PostHog ignores it. Every series' event and filters must match, as PostHog's runner ANDs them; the
  answer is named after the first. Other node kinds (actions, data warehouse) answer 400.
- `dateRange` and `interval` as §2 (default `day`); `properties` as §4; `filterTestAccounts` as §4.
  `aggregation_group_type_index` (0 to 4) makes the actor the event's group of that type, new in the period the group
  was created; events without one don't count. `customAggregationTarget: true` answers PostHog's 400. `samplingFactor`
  other than 1 answers 400: Oxtrail reads every event. `lifecycleFilter` (`toggledLifecycles`, `showLegend`, …) only
  steers the chart and is accepted as it is; the portal hides the statuses `toggledLifecycles` leaves out.
- Periods run from the one holding `date_from` to the one holding `date_to`; with `explicitDate`, only those that
  start within the range, at whole seconds. `"all"` starts at the first matching event's own time, not its day.
  Events are read from one period before the first to the end of one after the last.
- The actor is the person, whatever distinct IDs it used, or the group. Personless events
  (`$process_person_profile: false`) don't count. For each period an actor is active in: **new** when it is the
  actor's first active period read and the person (group) was created in it, **returning** when it was active the
  period before, **resurrecting** otherwise; **dormant**, counted below zero, in the period after an active one
  without activity.
- `results`: four rows, new, returning, resurrecting, dormant: `{"count": 3.0, "data": [0.0, 2.0, 1.0], "days":
  ["2020-01-09", …], "labels": ["9-Jan-2020", …], "label": "$pageview - new", "order": 0, "custom_name": null,
  "status": "new"}`; `days` adds the time to hours only (`2020-01-09 13:00:00`).
- Envelope: as trends (§7), with `resolved_date_range.read_from`, the start of the period before the first.

## 15. `StickinessQuery`

Taken from PostHog's stickiness runner (`products/product_analytics/backend/hogql_queries/stickiness/`).

- `series`: 1 to 50 `EventsNode`s as §14, each counted on its own. `math: "unique_group"` with
  `math_group_type_index` (0 to 4) counts the event's groups; `math: "hogql"` answers 400; any other math counts
  persons.
- `dateRange` as §2 with `daysOfWeek` (1 Monday to 7 Sunday; none or all seven keep every day), `interval`,
  `properties`, `filterTestAccounts` and `samplingFactor` as §14, `compareFilter` as trends (§6),
  `intervalCount` (1 to 365), and `stickinessFilter`: `computedAs: "cumulative"` and `stickinessCriteria`
  `{operator: "gte" | "lte" | "exact", value: 1 to 1,000,000}`. Its display fields are accepted as they are.
- Events count from the start of the range to `date_to` at whole seconds, both included. An actor's interval counts
  when it has an event of the series, or as many events as the criteria ask; the answer gives, for each number of
  intervals, the actors with that many. Intervals are calendar ones (weeks from Sunday) without `intervalCount`;
  with it, whole intervals counted back from `date_to` as ClickHouse's `age` counts them, `intervalCount` to each.
- `results`: per series, and with a comparison the previous period's row after each (`compare: true`,
  `compare_label` `current` or `previous`): `{"count": 3, "data": [1, 0, 2], "days": [1, 2, 3], "labels": ["1 day",
  "2 days", "3 days"], "label": "$pageview", "custom_name": null, "order": 0}`. `days` runs from 1 to the range's
  intervals (divided by `intervalCount`, rounded up), and on to any larger number seen. `count` is the actors;
  cumulative turns each number into the actors with that many or more and labels it `"2 days or more"`. Rows have no
  `action` key, as PostHog's runner gives none.
- Envelope: as trends (§7); `resolved_compare_date_range` is null.
