# Logs

Taken from PostHog's logs intake (`rust/capture-logs`, MIT, "Copyright (c) 2023 PostHog"), its logs API
(`products/logs/backend/`), its logs retention (`posthog/models/team/logs_retention.py`, the team serializer,
`nodejs/src/logs/`, the `logs34` table), the MCP server's logs tools, and the senders: posthog-js and the native
SDKs' `captureLog`, and Convex's PostHog log stream. Read on 2026-12-01. Oxtrail's code: `src/logs/`,
`src/retention.rs`. Checked with PostHog's MCP server in `tests/mcp`.

## 1. Intake: `POST /i/v1/logs` (also `/i/v1/logs/`, `/v1/logs`)

- Token: the `Authorization` header when there is one (`Bearer <token>`, or the token alone), else `?token=`.
  Missing → 401 `{"error": "No token provided"}`; empty, over 64 characters, not ASCII, NUL, or a personal key
  (`phx_`) → 401 `Invalid project API key (<reason>)…`. **An unknown token answers 200** and its logs are dropped,
  as PostHog does.
- Body: OTLP protobuf (`ExportLogsServiceRequest`), else OTLP/JSON, else JSON lines of requests, whatever the
  `Content-Type`. Gzip by `Content-Encoding`, by posthog-js's `?compression=gzip-js`, or by gzip's magic bytes;
  `deflate` too; other encodings → 415. Over 2 MiB, before or after decompression → 413 (PostHog's
  `MAX_REQUEST_BODY_SIZE_BYTES`). Undecodable → 400. The token is looked up first: an unknown token's body is
  not read at all, so it answers 200 even when undecodable (PostHog: 400).
- Rows: one request's rows may expand to at most **32 MiB**, counted as PostHog's capture-logs counts them (256
  bytes a row, plus its body, attributes, service name, scope and event name, plus 64 bytes an attribute; a
  resource's attributes once per request) → 413 `{"error": "Request expands to more than 33554432 bytes of rows.
  Send fewer records per request."}`. PostHog's limit is 256 MiB (`MAX_EXPANDED_REQUEST_BYTES`); Oxtrail's is
  lower, as one process holds them, and an exporter's batch (512 records in the OpenTelemetry SDKs, 8,192 in the
  Collector) stays far below it.
- Answer, once the rows are stored: 200 with an empty `application/x-protobuf` body for protobuf requests, `{}`
  otherwise. When they can't be stored now, 503, which the SDKs retry. The rows go through the writer that
  stores events, 1,000 to a transaction with event batches in between. CORS mirrors the origin, for browsers.
- A resource's attributes are stored once per project and fingerprint (`log_resources`), not on every row as
  PostHog's columnar table holds them; the API answers `resource_attributes` on every row all the same.
- One row per log record: `timestamp` (from `timeUnixNano`; 0 means now; more than 24 hours off means now, the
  original kept in the attribute `posthog.original_timestamp`), `observed_timestamp` (when received), `body` (a
  string as is, anything else as JSON text), `severity_text`/`severity_number` (a number above 0 decides: 1–4 trace,
  5–8 debug, 9–12 info, 13–16 warn, 17–20 error, 21–24 fatal; else a level in a JSON body, else the text; unknown is
  info), `attributes` and `resource_attributes` (strings as they are, other values as JSON text, missing as `""`),
  `service_name` (the resource's `service.name`, `""` without), `resource_fingerprint` (a hash of the resource's
  attributes, as a decimal string), `instrumentation_scope` (`name@version`), `event_name`, `trace_id`, `span_id`.
- Not yet: log-pattern masking, the Datadog, Vercel and Firehose routes, traces and metrics.

## 2. Querying: `/api/projects/:id/logs/<action>/` (also under `/api/environments/`)

Bodies are `{"query": {...}}`. Filters: `dateRange` (relative or ISO, exact, `-1h` by default except for `query`,
where it's required), `severityLevels`, `serviceNames`, `searchTerm` (in the body, ignoring case), `filterGroup` (a
list, or AND/OR groups, of `{key, type, operator, value}` with `type` `log` (keys `message`, `severity_level`,
`service_name`, `trace_id`, `span_id`, `event_name`), `log_attribute` or `log_resource_attribute`, and the operators
of event filters), `sessionId` (any of PostHog's session keys, in attributes or resource attributes),
`resourceFingerprint`. `severityLevels` and `serviceNames` hold at most 1,000 items each, and `filterGroup` has the bounds of
[query.md](query.md) §12, or 400.

| Action | Answer |
|---|---|
| `POST query/` (+ `orderBy` `latest`/`earliest`, `limit` 1000 up to 2000, `after` cursor, `excludeAttributes`, `liveLogsCheckpoint`) | `{query, results, hasMore, nextCursor, maxExportableLogs: 10000, columns: null}`; each row `{uuid, trace_id, span_id (uppercase hex, zeros when unset), body, attributes, timestamp, observed_timestamp, severity_text, severity_number, level, resource_attributes, resource_fingerprint, instrumentation_scope, event_name, live_logs_checkpoint}`. The cursor is base64 of `{"timestamp", "uuid"}` |
| `POST count/` | `{count}` over `[from, to)` |
| `POST count-ranges/` (+ `targetBuckets`, 10, at most 100) | `{ranges: [{date_from, date_to, count}], interval: "5m"}`, empty buckets left out |
| `POST sparkline/` (+ `sparklineBreakdownBy` `severity` or `service`) | `[{time, severity\|service, count}]` over about 50 buckets; the top 10 values, the rest as `$$_posthog_breakdown_other_$$`; empty buckets as `(no value)`, 0 |
| `GET attributes/?attribute_type=log\|resource&search=&limit=&offset=&dateRange=` | `{results: [{name, propertyFilterType, matchedOn: "key"}], count}` |
| `GET values/?key=&attribute_type=&value=&limit=&offset=` | `{results: [{id, name, count}], refreshing: false}`, most frequent first (resources' `service.name`: below) |
| `GET has_logs/` | `{hasLogs}` |

`attributes/` reads the newest 20,000 lines of the range, so a name seen only in older lines is left out. `values/`
looks in the newest 200,000 lines of the range from the `serviceNames` asked for, reads the newest 20,000 of them
that have the key (and contain `value`), and counts within those; a value only in older lines is left out.
`values/?key=service.name&attribute_type=resource` lists every service whose resource was seen since the range
began, most recently seen first, each with `count` 0, narrowed by `value` and `serviceNames`; a range with an end
(`date_to`) counts its lines by service instead, most frequent first.

Not yet: `facet_values`, `impact`, `group-by`, `services`, `patterns`, `context`, anomalies, alerts, saved views and
`customColumns`, `personId`.

### Live tail

From PostHog's logs viewer (`products/logs/frontend/components/LogsViewer/data/logsViewerDataLogic.ts`) and query
runner (`products/logs/backend/logs_query_runner.py`).

- `live_logs_checkpoint`, the same on every row: every line of the project observed before it is stored. It's the
  arrival time of the earliest request still being written, else now, taken before the rows are read. PostHog's is
  the earliest, over its Kafka partitions, of the latest `observed_timestamp` ingested.
- `liveLogsCheckpoint` (on `query/` only, as in PostHog): the lines observed at it or after, `observed_timestamp >=
  checkpoint`, with the other filters, the range, the order and `limit` as without it. ISO 8601, without an offset
  meaning UTC, as Python's `fromisoformat` reads it; empty means none; anything else → 400 `{"error": "The
  liveLogsCheckpoint isn't valid."}` (PostHog's runner raises a `ValueError`).
- A client that sends back the checkpoint of its last answer gets each line stored since: a late batch timed before
  the lines it shows, the lines of a request half-written when it last asked, and lines that share a microsecond.
  As in PostHog, some come twice (those observed at the checkpoint, and those of a request still being written);
  tell them apart by `uuid`. Also as in PostHog: when more than `limit` lines arrive between two polls, only the
  newest `limit` by `timestamp` come and the next checkpoint passes the rest; a line timed outside the range never
  comes; an answer without rows carries no checkpoint, so the client keeps its old one.
- A checkpoint inside the range is read through the `uuid` key, not the range: a line's v7 uuid is never older than
  its arrival, so the lines since a checkpoint are among those from its millisecond's first uuid. An older
  checkpoint reads the range.
- The dashboard's Logs tab, as PostHog's viewer: "Live tail" polls `query/` with the page's filters, range and the
  last checkpoint, 250 lines at a time, a second after each answer, waiting 1.5 times longer after each that brought
  nothing, up to 5 s; new lines go in by uuid, newest first, and the page keeps the newest 250. A new search or a
  failed poll stops it; a hidden tab doesn't poll. Unlike PostHog's, a hidden tab picks up again once shown, a
  stopped tail can start again at any time (PostHog's expires 30 s after it stops, until the next search), and "Load
  more" goes on after the last line kept.

Not yet, for live tail: the sparkline's live merge (Oxtrail's Logs tab has no sparkline) and keyboard shortcuts.

## 3. Retention

- PostHog keeps a project's logs `logs_settings.retention_days` days, **14** when unset
  (`DEFAULT_LOGS_RETENTION_DAYS`; ingestion's `logsSettings.retention_days ?? 14`). `logs_settings` is a JSON field
  of the team, `null` by default, changed by admins with `PATCH /api/projects/:id/` (also `/api/environments/`),
  replaced whole.
- PostHog accepts 14 or 30; with the `logs-settings-custom-retention` flag, 14 or any multiple of 30 up to 2580
  (86 thirty-day months); above 14 needs the paid `logs_retention_30d` feature (403 otherwise). Refusals, 400:
  not an integer (`true` included) → `retention_days must be an integer`; another number → `retention_days must be
  14 or a multiple of 30 days, up to 2580`; not an object → `logs_settings must be an object or null.`. A change
  sets `retention_last_updated`, and another within 24 hours is refused (`You can only update retention settings
  once per 24 hours. …`). Its settings offer 14 days, 30 days, 90 days, 1 year (360 days) and whole months.
- Ingestion stamps each row with the period (or a matching retention rule's), and ClickHouse drops it once
  `timestamp + retention_days` has passed (`original_expiry_timestamp`; `TTL` with `ttl_only_drop_parts`, partitions
  per expiry day, so within the day after). A change applies to logs taken after it.
- Oxtrail: the same `logs_settings`, values and messages, as PostHog with custom retention on and every feature
  available (self-hosted, no plans); the dashboard's Settings offer the four presets. `null`, or an object without
  `retention_days`, goes back to 14; other keys aren't kept. `GET` answers `null` until it's set, then
  `{"retention_days": N}`. Every hour (the first time a minute after start), Oxtrail deletes the logs whose
  `timestamp` is `retention_days` or more days old, 2000 rows at a time through the writer, and the resources
  no record has named for a day longer.
- Deviations: the project's current period applies to every stored log, so shortening it deletes older logs at the
  next round, and lengthening it keeps logs PostHog would drop at their stamped period; no 24-hour limit on
  changes; no retention rules.
