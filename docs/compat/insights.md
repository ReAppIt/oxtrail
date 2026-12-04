# Saved insights and dashboards

Taken from PostHog's insights and dashboards APIs (`products/product_analytics/backend/presentation/insight.py`,
`products/dashboards/backend/`) and the MCP server's tools for them (`insights-list`, `insight-get`,
`insight-create`, `insight-update`, `insight-delete`, `insight-query`, `dashboards-get-all`, `dashboard-get`,
`dashboard-create`, `dashboard-update`, `dashboard-delete`, `dashboard-create-tile`, `dashboard-delete-tile`,
`dashboard-insights-run`), all MIT, read on 2026-12-01. Oxtrail's code: `src/api/insights.rs`. Checked with PostHog's MCP server in `tests/mcp`.

## Conventions

- Under `/api/projects/{id}/`; signed in by session or personal API key. Insights, dashboards and tiles have integer
  ids, as in PostHog.
- Lists: `?limit=` (100, at most 1,000) and `?offset=`; `{"count", "next", "previous", "results"}`.
- Deleting is `PATCH {"deleted": true}` (soft: the object then answers 404 and leaves lists); `DELETE` answers 405
  with an empty body.
- Errors: 400 `{"type": "validation_error", "code": "invalid_input", "detail", "attr"}`; 404 when missing.
- Results: nothing is cached, so an insight's `result` is null unless the request has `?refresh=` (any value but
  `false`, `0`, `no` or a cache-only mode), which runs its query then. `run_insights` always runs them. A list runs only
  the insights of its page. All the insights one request runs share one budget of numbers, rows and counts and one
  wait for a turn ([query.md](query.md) §12, §13).

## Insights `insights/`

- `GET insights/`: newest change first; filters `short_id`, `search` (name, derived name, description, tags),
  `saved`, `favorited`.
- `GET insights/{id}/`: by numeric id or `short_id`.
- `POST insights/` (201): `query` (required), `name`, `derived_name`, `description`, `tags`, `favorited`, `saved`
  (default true), `dashboards`. A bare `TrendsQuery`, `FunnelsQuery`, `RetentionQuery` (and the other chart kinds)
  is stored inside `{"kind": "InsightVizNode", "source": …}`, a `HogQLQuery` inside a `DataVisualizationNode`.
- `PATCH insights/{id}/`: any of those; `query: null` or `{}` answers 400. `saved` becomes true unless sent.
  `last_modified_at`/`_by` change only with `name`, `description` or `query`. `dashboards` replaces the insight's set
  of dashboards: tiles on others are removed, removed ones restored, new ones created; an unknown dashboard answers
  400 `Dashboard not found: 12, 13`.
- The object: `id`, `short_id` (8 letters and digits), `name`, `derived_name`, `query`, `order` (null), `deleted`,
  `dashboards`, `dashboard_tiles` (`[{id, dashboard_id, deleted}]`), `result` and, after a run, `last_refresh`,
  `cache_target_age`, `next_allowed_client_refresh`, `hasMore`, `timezone`, `resolved_date_range` from the query's
  response; `created_at`, `created_by` and `last_modified_by` (`{id, uuid, distinct_id, first_name, last_name,
  email, …}`), `description`, `updated_at`, `tags`, `favorited`, `saved`, `is_sample` (false), `last_modified_at`,
  `user_access_level` (`editor`), `is_cached` (false), `query_status` (`{error: true, error_message}` when the query
  fails, with `error_code: "rate_limited"` when it found too many queries running, [query.md](query.md) §13; the
  request still answers 200), `alerts` (`[]`), and nulls for the rest PostHog has.

## Dashboards `dashboards/`

- `GET dashboards/`: pinned first, then by name; `search`, `pinned`. Rows without `tiles` and `filters`.
- `GET dashboards/{id}/`: with `tiles`, in grid order (`layouts.sm.y`, then `x`, then id; unplaced last).
- `POST dashboards/` (201): `name`, `description`, `pinned`, `tags`, `filters`.
- `PATCH dashboards/{id}/`: those, `deleted`, and `tiles`: `[{id, layouts?, color?, deleted?}]` edits or removes a
  tile; `[{text: {body}, layouts?}]` adds a text tile. Adding an insight goes through the insight's `dashboards`, or:
- `POST dashboards/{id}/add_insight/` `{insight_id}` → `{id, dashboard_id, deleted}`; `POST …/delete_tile/`
  `{tile_id}` → 204; `POST …/create_text_tile/` `{body (1 to 4,000 characters), layouts?, color?}` → 201 tile.
- `GET dashboards/{id}/run_insights/?output_format=optimized|json&tile_ids=1,2&max_result_chars=2000`: `{"results":
  [{id, insight: {id, short_id, name, derived_name, result, warnings, user_access_level}, order, last_refresh,
  is_cached}]}`, one per insight tile; `optimized` (the default) gives `result` as JSON text cut to
  `max_result_chars`.
- Dashboard `filters` (`date_from`, `date_to`, `properties`) apply to every tile: the dates replace the insight's
  `dateRange`, the properties are added to its own.
- The tile: `id`, `insight` (the object above, or null), `text` (`{id, body, …}` or null), `layouts`, `color`, `order`,
  `last_refresh`, `is_cached`, and nulls for `button_tile`, `widget`, `filters_overrides`, `show_description`,
  `transparent_background`, `group_key`, `badge`.

Not yet: per-tile filter overrides, variables, sharing, templates, duplicating, moving and copying tiles, last-viewed
times, insight alerts and activity.
