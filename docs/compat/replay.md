# Session replay

Taken from PostHog's remote config (`posthog/models/remote_config.py`), capture's recordings route
(`rust/capture`, MIT, "Copyright (c) 2023 PostHog"), its replay ingestion (`nodejs/src/ingestion/pipelines/
sessionreplay/`), its session recordings API and retention (`posthog/session_recordings/`, the team model and
serializer), the MCP server's replay tools, and
the senders: posthog-js 1.456.2, posthog-ios 4.2.1, posthog-android 4.2.2, posthog-react-native 4.88.2 and
posthog_flutter 6.1.1. Read on 2026-12-01; nothing from PostHog's `ee/`. Oxtrail's code: `src/replay/`, the
player in `apps/app/src/lib/replay.ts` and `apps/app/src/components/replay-player.tsx`, retention in
`src/retention.rs`. Checked with PostHog's MCP server in `tests/mcp`.

## 1. Turning recording on

- A project records when `session_recording_opt_in` is true (off by default, as in PostHog): the dashboard's
  Settings, or `PATCH /api/projects/:id/` `{"session_recording_opt_in": true}`. `capture_console_log_opt_in`
  (on by default) keeps browser console logs in recordings.
- `/array/<token>/config` and `/flags?config=true` then answer `sessionRecording` as PostHog's default for a team
  with recording on: `{"endpoint": "/s/", "consoleLogRecordingEnabled": <console setting>, "recorderVersion":
  "v2", "version": 1, "sampleRate": null, "minimumDurationMilliseconds": null, "linkedFlag": null,
  "networkPayloadCapture": null, "masking": null, "urlTriggers": [], "urlBlocklist": [], "eventTriggers": [],
  "triggerMatchType": null, "scriptConfig": null, "domains": [], "recordCanvas": false, "canvasFps": null,
  "canvasQuality": null}`; else `false`. posthog-js records on any object; the mobile SDKs also need their own
  `sessionReplay` option. The config is cached for 5 minutes (`Cache-Control: public, max-age=300`).
- posthog-js loads its recorder from `/static/<version>/lazy-recorder.js`, which redirects to npm (intake.md §7),
  unless the app bundles it (`import "posthog-js/dist/lazy-recorder"`, as `examples/react` does).

## 2. Intake: `/s/` and `/s` (any method)

- Body decoding as legacy capture's, without the second base64 pass: gzip by magic bytes (posthog-js sends gzip as
  `text/plain` with no hint), `Content-Encoding: gzip` (mobile), `?compression=`, form `data=`. At most 25 MiB on
  the wire (PostHog's `RECORDING_BODY_SIZE`), 100 MiB decoded (413 beyond; PostHog's decoded cap is its Kafka
  producer's message size).
- The first event's token and the project it names are checked before the snapshots are read, then each
  snapshot is read on its own and written into the block as it comes. The block keeps at most 1,000 console lines
  for filters, each at most 16 KiB (§4.1).
- A JSON array of `$snapshot` events, or one event. The first event gives the token (top-level `token`, `$token`
  or `api_key`, else `properties.token`), `distinct_id` (top-level, else `properties.distinct_id`), `$session_id`,
  `$window_id` (default: the session id), `$snapshot_source` (default `web`) and `$lib` (default: the User-Agent's
  product when it names `posthog`). Every event's `$snapshot_data` (an array, or one object) joins the request's
  events.
- Answers, worded as PostHog's capture words them:

| Status | Body | When |
|---|---|---|
| 200 | `{"status":"Ok"}` | stored, or dropped: the token belongs to no project, or to one with recording off (PostHog's replay ingestion knows only teams with `session_recording_opt_in`) |
| 204 | empty | the same with `?beacon=1` |
| 400 | `request holds no event` | `[]` |
| 400 | `event submitted without a distinct_id` | none, or empty |
| 400 | `replay event submitted without session id` | no `$session_id` |
| 400 | `replay event has invalid session id` | not a string of 1 to 70 `[A-Za-z0-9-]` |
| 400 | `replay event submitted without snapshot data` | an event without `$snapshot_data` |
| 400 | `failed to parse request: …` | undecodable |
| 401 | `event submitted without an api_key`, `API key is not valid: …` | |
| 503 | `transient error, please retry` | the writer can't take it now; SDKs retry |

- Events kept, as PostHog's ingestion keeps them: objects with a numeric `timestamp` above 0, within 7 days of
  now. With a `sent_at` (posthog-js puts it in each event; else `?_=`/`?sent_at=` in ms), timestamps are shifted by
  the clock skew rounded to 5 minutes. A request left with no events is answered 200 and stores nothing.
- Each request is one **block**: gzipped JSON lines `[windowId, event]`, events as sent (posthog-js's
  `cv: "2024-10"` fields stay packed). Blocks are written by the events writer, between event batches, and the
  answer waits until the block is stored.

## 3. Per-recording summary

Each block adds to its recording, as PostHog's `session_replay_events` sums blocks:

| Field | From |
|---|---|
| start, end | min and max event `timestamp` |
| `start_url` | the earliest block's first `data.href`, or `data.payload.href` of a custom event other than `$json_ld`; trimmed, ≤ 4 KiB |
| `click_count` | incremental (3) mouse interactions (source 2) of type click, double click, context menu or touch end |
| `keypress_count` | incremental inputs (source 5) |
| `mouse_activity_count` | incremental mouse moves, mouse interactions and touch moves (sources 1, 2, 6) |
| active time | PostHog's segmenter per block: incremental events of sources 1–7 and 12 are active; a segment breaks after 5 s without one; each active segment counts at least 1 ms |
| console counts | `rrweb/console@1` plugin events: `warn`/`countReset` → warn, `error`/`assert` → error, others → log; only while `capture_console_log_opt_in` is on |
| size, event and message counts | bytes of the block's lines, events, requests |
| source, library, distinct id | the first block's |

## 4. Reading: `/api/projects/:id/session_recordings/` (also under `/api/environments/`)

- `GET …/` lists the recordings kept at this time (§6): `{"results": [...], "has_next", "version": 4,
  "next_cursor"?}`. Query parameters are JSON-decoded when they parse, as PostHog reads them; an unknown one is a
  400. Supported: `date_from` (`-3d` by default) and `date_to` on the start, `limit` (50, at most 500), `offset`, or `after`
  with the previous `next_cursor` (base64 of `{"order_value", "secondary_value"}`), `order` (`start_time`,
  `duration`, `recording_duration`, `active_seconds`, `inactive_seconds`, `console_error_count`, `click_count`,
  `keypress_count`, `mouse_activity_count`, `activity_score`, `recording_ttl`) and `order_direction` (`DESC`),
  `session_ids`, `person_uuid`, `distinct_ids`, `properties`, `events`, `console_log_filters`, `actions`,
  `operand`, `event_match_scope` and `having_predicates`, combined as §4.1 says. `events` and `actions` together are at
  most 32, event and group property filters in `properties` (each a search of the window's events) at most 32, and
  `session_ids` and `distinct_ids` at most 1,000 each, or 400; property filters have the bounds of
  [query.md](query.md) §12. Accepted and ignored:
  `filter_test_accounts`, `hide_viewed_recordings`, `comment_text`, `session_recording_id`,
  `user_modified_filters`, `experiment_exposure`, `modifiers`, `tags`.
- A recording: `id`, `distinct_id`, `viewed` (by you), `viewers` (others' emails), `recording_duration`,
  `active_seconds`, `inactive_seconds`, `start_time`, `end_time`, the counts, `start_url` (≤ 512 characters),
  `person` (`{id, uuid, name, distinct_ids (≤ 10), properties, created_at, last_seen_at: null}`, or for a distinct
  id with no person `{id: null, uuid: uuid5(932979b4-…, "<project>:<distinct_id>"), name: null, distinct_ids:
  [distinct_id], properties: {}, created_at: null}`), `snapshot_source`, `snapshot_library`, `ongoing` (a block in
  the last 5 minutes), `activity_score` (PostHog's formula, 0 to 100; `null` on a single recording),
  `external_references: []`, `matches_filters: true`, `total_size`, `event_count`, `retention_period_days` (its
  period in days), `expiry_time` (the start of its UTC day plus that period) and `recording_ttl` (whole UTC days
  from today to `expiry_time`), as §6 has them.
- `GET …/:id/` one recording, 404 `Recording not found`, also once it has expired, as are its `snapshots/` and
  `console_logs/`. `PATCH …/:id/` `{"viewed": true}` marks it watched (`{"success": true}`; `analyzed` is
  accepted). `GET …/:id/viewed/` `{"viewed", "other_viewers"}`.
- `DELETE …/:id/` 204; `POST …/bulk_delete/` `{"session_recording_ids": [1..100]}` →
  `{"success", "deleted_count", "total_requested", "failed_ids"}`. Deletes go through the writer too.
- `GET …/:id/snapshots/` lists blocks: `{"sources": [{"source": "blob_v2", "start_timestamp", "end_timestamp",
  "blob_key": "<index>"}], "replay_proxy_token": null, "block_token": null, "block_token_expires_at": null}`.
  `?source=blob_v2&start_blob_key=A&end_blob_key=B` (inclusive, at most 100 blocks) answers the blocks' JSON lines
  as `application/jsonl`. Deviation: `decompress=false` is answered the same way, not as PostHog's length-prefixed
  snappy blocks; PostHog's player falls back to plain lines.
- `GET …/:id/console_logs/` `{"results": [{timestamp, level (info, warn, error), message (≤ 3000 characters),
  truncated}], "has_more", "console_log_capture_enabled", "logs_expired": false}`; `level` (comma list), `after`,
  `before`, `limit` (100, ≤ 500), `offset`.
- `POST /api/(projects|environments)/:id/query/` with `{"query": {"kind": "RecordingsQuery", ...}}` runs the same
  list for PostHog's MCP server, with `next_cursor` (or `null`), `query`, `is_cached`, `last_refresh`, `timezone`.

### 4.1 Filters

Taken from PostHog's recordings list (`posthog/session_recordings/queries/session_recording_list_from_query.py`,
`sub_queries/events_subquery.py`, `queries/utils.py`) and the replay ingestion's console log recorder
(`nodejs/src/ingestion/pipelines/sessionreplay/sessions/session-console-log-recorder.ts`), MIT.

- **Events** (`events: [{"id", "name", "type": "events", "properties"?, "negation"?}]`): each entity is its own
  condition, "the session has an event named `name` (else `id`; `id: null` means any event) whose own
  `properties` (event and person filters) hold on that same event". A `negation: true` entity leaves out sessions
  with any such event, whatever the operand.
- **Event properties** in `properties` (`type: "event"`, or no `type`): each is "the session has an event where it
  holds". Under `AND`, a negative one (`is_not`, `is_not_set`, `not_icontains`, `not_regex`, `not_starts_with`,
  `not_ends_with`) instead leaves out sessions with any event matching its positive twin; under `OR` it is an
  ordinary "an event where it holds". `$lib` reads the recording's `snapshot_library`. Without patterns (`[]`, `null`
  or no `value`), `not_regex`, `not_starts_with` and `not_ends_with` under `AND` leave out every session with an event
  in the window, as in PostHog, whose twin without patterns is true. Deviation: `is_not` without values becomes
  `exact` without values, which Oxtrail reads as not set ([query.md](query.md) §4), so it leaves out only the sessions
  with an event without the property; PostHog leaves out every session with an event.
- **Which events count**: events with a `$session_id`, from a day before `date_from` (`-3d` unless set) to a day after
  `date_to` (else now), never past now, and of `session_ids` when given. `event_match_scope: "recording"` also keeps
  them within a minute of the recording's start and end.
- **Console logs** (`console_log_filters: [{"type": "log_entry", "key": "level"|"message", "operator", "value"}]`):
  the session has one console line on which they hold, joined by `operand`, within the same days as events. Lines
  are stored as recordings arrive, while `capture_console_log_opt_in` is on, as PostHog's replay ingestion keeps
  them: level `warn`/`countReset` → `warn`, `error`/`assert` → `error`, anything else `info`; the message the
  non-empty text items of the payload, each cut to 2,999 characters, joined by spaces; one line per level and
  message in each request's block. posthog-ios (and react-native and flutter on iOS) sends the payload as one
  string, which PostHog's ingestion stores as an empty message; Oxtrail keeps it as one item, so a message filter
  finds those lines. Oxtrail's own caps, where PostHog has none: a message is cut to 16 KiB, and a block keeps its
  first 1,000 distinct lines; the rest still count in the console counts and stay in the block for playback, but
  no filter finds them ([intake.md](intake.md) §8). They are deleted with their recording, and when it expires. **Recordings stored before Oxtrail kept console lines
  (before migration `0013`) have none and are never found by a console log filter.**
- **Actions**: Oxtrail has none, so any action, in `actions` or an `events` entity of `type: "actions"`, answers
  PostHog's 400 for an unknown one, `Action ID <id> does not exist!`. `actions: []` changes nothing.
- **Combining**, as PostHog does: the events, event property, person property and console log conditions are one
  group, joined by `operand`; the `type: "recording"` properties (and `$lib`) another, joined by `operand`; the two
  groups, `having_predicates`, the people (`person_uuid` or `distinct_ids`), the dates and the sessions left out by
  negations are all ANDed. So "match any" never lets a recording property alone stand for an event filter.
- Deviation: PostHog caps each list of matching sessions at 1,000,000; Oxtrail scans the events of the window
  (through the `(project_id, timestamp_ms)` index) without a cap. `GET …/matching_events/`, the player's
  highlighting, isn't served yet.

## 5. Playback in the dashboard

- posthog-js's own rrweb (`posthog-js/dist/rrweb`, MIT), as PostHog's player uses it, loaded only on the player page.
- Before replaying: `cv: "2024-10"` fields are unpacked (each character one gzip byte; full snapshot `data`,
  mutation `adds`, `removes`, `texts`, `attributes`, style sheet `adds`, `removes`).
- Mobile recordings are screenshots (every current mobile SDK sends `type: "screenshot"` wireframes): each frame,
  or each mutation of frames, becomes a page holding the images where the SDK drew them, and touches point at it.
  This is Oxtrail's own transform, not PostHog's wireframe transformer.
- The list filters by a performed event and by console level and text, with "match all" or "any" (§4.1).
- Not yet: playlists, comments, network requests in the player. Mobile
  recordings are checked on devices in the Devices workflow: posthog-android, posthog_flutter and
  posthog-react-native on an Android emulator, posthog-ios on a simulator.

## 6. Retention

- PostHog: the team's `session_recording_retention_period`, one of `30d`, `90d`, `1y`, `5y` (30, 90, 365 and 1825
  days, `posthog/session_recordings/data_retention.py`). The model's default is `30d` (PostHog Cloud); self-hosted
  PostHog creates teams with `5y`. `PATCH /api/projects/:id/` with another value → 400 `Must provide a valid
  retention period. Options are: ['30d', '90d', '1y', '5y'].`; a period above the organization's plan is refused,
  and a Temporal workflow (`enforce-max-replay-retention`) lowers teams above theirs.
- Ingestion looks up a session's period when its first block arrives (cached per session for 24 hours) and stamps
  it on its blocks (`retention_period_days`). The list reads `max(retention_period_days)`, `expiry_time =
  dateTrunc('DAY', start_time) + coalesce(retention_period_days, 30) days`, `recording_ttl = date_diff('DAY', now,
  expiry_time)`, and keeps `HAVING expiry_time >= now`; a single recording past it is 404. So a change applies to
  recordings that start after it. Blocks go to a separate storage per period; the metadata rows have no TTL, so
  the list's `HAVING` is what hides an expired recording.
- Oxtrail: the same setting, values and message, `30d` when unset (PostHog's model default, not self-hosted
  PostHog's `5y`: one database file has to stay bounded); the dashboard's Settings
  offer the four. A recording keeps the period its project had when its first block arrived. Recordings stored
  before Oxtrail had retention have none, so the project's current period applies to them (PostHog: 30 days).
  Expired recordings are hidden at once, and deleted with their blocks and views by the hourly job (the first round
  a minute after start), 20 at a time through the writer.
- Not done: plans and their limits.
