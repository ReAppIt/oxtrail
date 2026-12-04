# Projects, event and property definitions

Taken from PostHog's property definitions service (`rust/property-defs-rs`: what each event records and how a
property's type is decided), its definitions APIs (`posthog/api/event_definition.py`,
`posthog/taxonomy/property_definition_api.py`), and its MCP server (`services/mcp`: `switch-project`,
`project-get`, `project-settings-update`, `event-definition-get`, `event-definition-create`,
`event-definition-update`, `property-definition-update`, `read-data-schema`), all MIT, read on 2026-12-01 at
`5be523f`. The enterprise serializers that add `description`, `verified` and `hidden` live in PostHog's proprietary
`ee/`, which was not read: those fields follow the MCP server's generated types (`EnterpriseEventDefinition`,
`EnterprisePropertyDefinition` in `services/mcp/src/api/generated.ts`). So does `read_taxonomy`, whose PostHog
implementation is in `ee/hogai/`: Oxtrail writes its own text. Oxtrail's code: `src/api/mod.rs`,
`src/definitions.rs`, `src/api/definitions.rs`, `src/api/taxonomy.rs`. Checked with PostHog's MCP server in `tests/mcp`.

## 1. Projects and paths

- A project's `id` is its number, an integer from 1, as PostHog's are; `project_id` repeats it and `uuid` is
  Oxtrail's UUID for it. A new project takes the highest number plus one. The number is also the project's in its
  Sentry DSN (`…/<number>`). A database from before numbers were unique gets them at its first start: oldest
  first, a project without one, or with one an older project has, takes the next free number.
- Every `/api/projects/:id/…` path takes the number, the UUID, or `@current` (the first project, `@me`'s `team`).
  `/api/environments/:id/…` is the same path under `projects`, as PostHog serves its project routes under both.
- Every `/api/` path answers with or without its trailing slash: PostHog's CLI leaves it out.
- `GET` and `PATCH /api/organizations/:org/projects/:id/` are `GET` and `PATCH /api/projects/:id/` (what
  `project-get` and `project-settings-update` call); another organization is a 404.
- A project carries `id`, `uuid`, `project_id`, `organization`, `name`, `api_token`, `timezone` (`UTC`),
  `week_start_day` (0), `test_account_filters` (`[]`), `test_account_filters_default_checked` (false),
  `session_recording_opt_in`, `capture_console_log_opt_in`, `session_recording_retention_period`, `logs_settings`,
  `autocapture_exceptions_opt_in` (true: every `$exception` becomes an issue), `autocapture_opt_out`,
  `autocapture_web_vitals_opt_in`, `capture_performance_opt_in`, `heatmaps_opt_in`, `surveys_opt_in` (false until set), and
  `created_at`. `PATCH` changes only the name, session replay, retention and `surveys_opt_in` settings and ignores the
  rest.
- What the MCP server looks up around a tool call answers empty: `GET …/integrations/` (an empty page),
  `…/business_knowledge/sources/availability/` (`has_sources` and `has_repositories` false),
  `…/data_catalog/metric_availability/` (`has_metrics` false), `…/mcp_server_installations/available_tools/`
  (`servers: []`).
- Any other `/api/` path answers 404 `{"type": "invalid_request", "code": "not_found", "detail": "Oxtrail doesn't
  serve surveys yet.", "attr": null}`, naming what the path is for from its words after the project or
  organization; the MCP server shows the agent that `detail`.

## 2. What an event defines

As property-defs-rs records it, from the event as stored (after intake's person and exception steps):

- Its name, unless `$$plugin_metrics` or longer than 200 bytes; nothing at all from an event that would make more
  than 10,000 updates (1, plus 2 per property, plus 1 per person property).
- `$groupidentify` defines only its name; its `$group_set` defines group properties of its type
  ([groups.md](groups.md)).
- Each property, except `$set`, `$set_once`, `$unset`, `$group_0` to `$group_4`, `$groups` and names longer than
  200 bytes, defines an event property and records that the event name carries it; `$feature/…` and
  `$feature_enrollment/…` properties are defined but not tied to the event, since flags are global.
- Each key of `$set` and `$set_once` defines a person property, except `$device_push_subscription_…`.
- A property's type comes from its name and value, PostHog's rules in order: `utm_…`, `$initial_utm_…`,
  `$feature/…`, `$feature_flag_response`, `$feature_flag_variant_key`, `$mcp_protocol_version` and
  `$survey_response…` are `String`; a name containing `time`, `date`, `_at`, `-at`, `createdat` or `updatedat` with
  a date-like text, or an integer of seconds within the last six months, is `DateTime`; then text `true`, `false`,
  `TRUE` or `FALSE` (trimmed) is `Boolean`, date-like text (RFC 3339, RFC 2822, or `YYYY-MM-DD` / `MM-DD-YYYY` with
  `-` or `/` and an optional time) `DateTime`, other text `String`, a number `Numeric`, `true`/`false` `Boolean`;
  null, arrays and objects give none. The first type found stays; later values never change it, a type someone
  set neither.
- An event definition's `created_at` is when the first event of the name arrived, `last_seen_at` the latest.

## 3. How they're kept

- The writer that stores events adds the definitions in the same transaction, in a savepoint so a failure there
  never loses the events. It remembers what it wrote (up to 100,000 names, properties and pairs each, then starts
  over), so an event writes only what is new: a name not written this clock hour, a property not yet written or
  written without a type that now has one, a pair not yet written.
- A database from before definitions were kept gets them from its stored events once: in the background after
  start, by event key, 2,000 events or 16 MiB of their properties per transaction, between event batches, with
  each event's arrival time. Its progress is stored, so a restart carries on where it stopped; shutting down
  doesn't wait for it.

## 4. The APIs

Under `/api/projects/:id/`; lists are `{count, next, previous, results}` with `limit` (100, at most 1,000) and
`offset`. Errors are 400 `{"type": "validation_error", "code": "invalid_input", "detail", "attr"}` and 404
`{"type": "invalid_request", "code": "not_found", "detail"}`.

- `GET event_definitions/`: most recently seen first by UTC day, never-seen last, then by name; with `search`
  (a part of the name, any case) the shortest names first. `ordering` (`name`, `last_seen_at`, `created_at`, `-`
  for descending, comma-separated) replaces that; `exclude_hidden=true` leaves hidden ones out.
- `GET event_definitions/by_name/?name=`: the definition of exactly that name; 404 `Event definition with name
  '<name>' not found`, 400 without `name`.
- `POST event_definitions/` (201) `{name, description?, tags?, verified?, hidden?}`: a definition before its first
  event, `created_at` and `last_seen_at` null until one arrives; 400 `Event definition with name '<name>' already
  exists`.
- `GET`, `PATCH event_definitions/:id/`: `description` (text or null), `tags` (replaced), `verified`, `hidden`.
  Hiding unverifies and verifying unhides; both at once is a 400 (`An event cannot be both hidden and verified`).
  Verifying sets `verified_at` and `verified_by`; every change sets `updated_at` and `updated_by`. A non-null
  `owner` is a 400: Oxtrail's users have no numeric ids.
- An event definition: `id` (a UUIDv5 of the project and name), `name`, `owner` (null), `description`, `tags`,
  `created_at`, `updated_at`, `updated_by`, `last_seen_at`, `last_updated_at`, `verified`, `verified_at`,
  `verified_by`, `hidden`, `is_action` (false), `enforcement_mode` (`allow`), and nulls or empty lists for
  `action_id`, `primary_property`, `scheduled_deletion_at`, `last_calculated_at`, `created_by`, `default_columns`,
  `media_preview_urls`, `volume_30_day`, `query_usage_30_day`.
- `GET property_definitions/`: `type` `event` (the default), `person`, or `group` with `group_type_index` (required
  for it, refused with another type); `session` lists none; another is a 400. Filters: `search`, `properties` (exact names, comma-separated), `is_numerical`, `event_names` (a JSON
  list) with `filter_by_event_names`, `excluded_properties` (a JSON list), `exclude_core_properties` (no `$`
  names), `exclude_hidden`, `is_feature_flag`. Event properties never list `distinct_id`, `$initial_referrer`,
  `$initial_referring_domain`, `$groups`, `$group_type`, `$group_key`, `$group_set` or `$group_0` to `$group_4`.
  Order: those seen on `event_names` first (`is_seen_on_filtered_events`, null without `event_names`), the
  shortest names first when searching, verified first, then by name.
- `GET`, `PATCH property_definitions/:id/`: as for events, plus `property_type` (`DateTime`, `String`, `Numeric`,
  `Boolean`, `Duration` or null).
- A property definition: `id`, `name`, `description`, `tags`, `is_numerical` (its type is `Numeric`),
  `property_type`, `updated_at`, `updated_by`, `is_seen_on_filtered_events`, `verified`, `verified_at`,
  `verified_by`, `hidden`, `warehouse_origin` (null), `type` (`event`, `person` or `group`), `group_type_index`
  (a group property's type index, else null).

## 5. `read_taxonomy`

`POST /api/projects/:id/mcp_tools/read_taxonomy/` with `{"args": {"query": {"kind", …}}}` answers 200 `{"success":
true, "content": "<text>"}`, or `{"success": false, "content", "error_type": "validation"}` for a read it can't
answer, which the MCP server shows the agent as the tool's error. The text, one line per item:

- `events` (`limit` up to 500, `offset`): the visible event names in the event list's order, each with
  `defined, not seen yet` or its description when it has one, and how to read the next page.
- `event_properties` (`event_name`): the visible properties the event carries, by name, with their types; an
  unknown event says so and points at `events`.
- `entity_properties` (`entity` `person` or `persons`, or a group type's name): the person or group properties
  with their types; `session` says Oxtrail has no session properties yet; anything else is refused, naming the
  project's group types.
- `event_property_values` (`event_name`, `property_name`) and `entity_property_values` (`entity`,
  `property_name`): the 25 most common values (each cut to 200 characters) with their counts, among the newest
  20,000 events of that name, persons, or groups of the type.
- `action_properties` and `action_property_values` are refused: Oxtrail has no actions yet.

## Differences from PostHog

- `owner` can't be set (Oxtrail's users have UUIDs, the API takes numeric user ids); there are no session property
  definitions, no `volume_30_day` or `query_usage_30_day`, no tags filter, `names`, `verified` or
  `exclude_stale` on the events list, and no definition `DELETE`.
- Self-hosted PostHog without its enterprise license refuses `description`, `verified` and `hidden` ("not supported
  by this deployment"); Oxtrail stores them, as PostHog Cloud does.
- PostHog spreads each name's hourly `last_seen_at` write over the hour with a per-name offset across its pods;
  Oxtrail, one process, writes at most once per clock hour.
- RFC 3339 dates are recognised by `jiff`, which takes a few forms chrono doesn't (such as a missing seconds field);
  such a value is `DateTime` in Oxtrail and `String` in PostHog.
- Lists read all of a project's definitions of the kind and sort them in memory, which suits thousands, not the
  millions PostHog's largest projects have.
- `read_taxonomy`'s text is Oxtrail's own; PostHog's comes from `ee/` and differs in wording and detail.
- `autocapture_exceptions_opt_in` is true while the SDKs' remote config still leaves posthog-js's exception
  autocapture off ([intake.md](intake.md)).
