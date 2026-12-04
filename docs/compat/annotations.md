# Annotations

Taken from PostHog's annotations (`products/annotations/backend/`: the model `models/annotation.py`, the serializer
`presentation/serializers.py`, the viewset `presentation/views/annotation.py`, the visibility rules
`logic/annotations.py` and the tests `tests/api/test_annotation.py`), the chart overlay
(`frontend/src/lib/components/AnnotationsOverlay/annotationsOverlayLogic.ts`) and the MCP server's annotation tools,
all MIT, PostHog read at `5519d055e38f` (2026-12-01); nothing under `ee/`. Oxtrail's code: `src/api/annotations.rs`,
`apps/app/src/lib/annotations.ts`, `apps/app/src/components/annotations.tsx`. Checked with PostHog's MCP server in
`tests/mcp`.

## 1. What is served

Notes pinned to a date (`date_marker`) that show on the portal's trends charts: on one insight, on one dashboard's
tiles, on every chart of the project, or on every chart of every project of the organization. The API answers
PostHog's routes, fields, filters and texts (§2); the portal shows the markers and lists the annotations (§3). The SDKs
and the CLI send none. Not yet: §7.

## 2. The API: `/api/projects/:id/annotations/…` (also under `/api/environments/`)

Signed in by session or personal API key, as the other project APIs.

| Method, path | Answer |
|---|---|
| `GET annotations/` | 200 `{"count", "next", "previous", "results"}` |
| `POST annotations/` | 201, the annotation |
| `GET annotations/:id/` | 200, the annotation; 404 `No Annotation matches the given query.` |
| `PATCH annotations/:id/` | 200; reaches a deleted annotation too, so `{"deleted": false}` restores it |
| `PUT annotations/:id/` | 200; a deleted annotation answers 404 |
| `DELETE annotations/:id/` | 405, empty body: deleting is `PATCH {"deleted": true}`, as the MCP tool `annotation-delete` does |
| `GET change_feed/` | 404 `Oxtrail doesn't serve the change feed yet.` (the MCP tool `change-feed-list`) |

### 2.1 The annotation

```json
{"id": 7, "content": "Shipped v2", "date_marker": "2024-01-02T03:04:05Z", "creation_type": "GIT",
 "dashboard_item": 12, "dashboard_id": 3, "dashboard_name": "Launch", "insight_short_id": "aB3dE5gH",
 "insight_name": "Signups", "insight_derived_name": "Pageview count",
 "created_by": {"id": "0193…", "uuid": "0193…", "distinct_id": "0193…", "first_name": "Ann", "last_name": "",
                "email": "ann@example.com", "is_email_verified": null, "hedgehog_config": null,
                "role_at_organization": null},
 "created_at": "2026-12-04T10:00:00.123000Z", "updated_at": "2026-12-04T10:00:00.123000Z", "deleted": false,
 "scope": "project", "emoji": "🚀", "hidden_in_user_interface": false}
```

- Times are UTC, `…Z`, with microseconds only when they have a fraction (DRF's form). Oxtrail keeps milliseconds.
- `created_by` is null for an annotation nobody made; its `id` is the user's uuid, as Oxtrail's user APIs give it.
- The insight and dashboard fields name the parent even after it is deleted (§2.4).

### 2.2 What a request may set

Checked in this order; the first refusal answers 400 (`{"type": "validation_error", "code", "detail", "attr"}`).

| Field | Rules and refusals |
|---|---|
| `content` | text or null, trimmed, at most 8,192 characters (`max_length`: `Ensure this field has no more than 8192 characters; it has 8193.`); a NUL is refused |
| `date_marker` | a time with or without a zone (none is UTC), or a date; else `Datetime has wrong format. Use one of these formats instead: YYYY-MM-DDThh:mm[:ss[.uuuuuu]][+HH:MM\|-HH:MM\|Z].` |
| `creation_type` | `USR` (the default) or `GIT`; else `"X" is not a valid choice.` |
| `dashboard_item` | an insight id of this project, live or the one already stored; else `Invalid pk "12" - object does not exist.` (`does_not_exist`); a non-integer `Incorrect type. Expected pk value, received str.` |
| `dashboard_id` | a dashboard id of this project, live or the one already stored; else `Dashboard not found.` |
| `deleted` | a boolean, not null |
| `scope` | `dashboard_item` (the default on create), `dashboard`, `project`, `organization`; `recording` answers the non-field `Recording scope is deprecated` |
| `emoji` | at most 16 characters (`max_length`, attr `emoji`); blank is null |
| `hidden_in_user_interface` | null (the default) or a boolean |

- `dashboard_item` scope needs an insight and `dashboard` scope a dashboard: `Set \`dashboard_item\` to the insight ID
  when the scope is \`dashboard_item\`.` and `Set \`dashboard_id\` to the dashboard ID when the scope is
  \`dashboard\`.` (attr the field), unless the stored annotation already lacked it (PostHog's legacy rows).
- A scope whose parent is deleted is refused: `This insight is deleted. Restore it, or pick a different scope.`, and
  the dashboard's equivalent.
- `POST` sets the project, the organization and `created_by` (the user who asks). A change sets the project to the
  one in the path: an `organization` annotation narrowed to `project` from another project of the organization moves
  there, as PostHog's serializer does.
- An insight or dashboard of another project is refused as unknown.

### 2.3 What the list and one annotation show

- A project sees its own live annotations and the `organization` ones of every project of its organization (a single
  organization in Oxtrail). Retrieve and update see the same set.
- Ordered by `date_marker` descending with undated ones first, then `id` descending (PostgreSQL's `-date_marker, -id`).
- `limit` 1,000 by default and at most (a larger one is cut); `offset`; `next` and `previous` are relative links with
  the same filters.
- Filters, on every route, retrieve and update included (PostHog's `_filters`):
  - `scope`: one of the scopes, `insight` as an alias of `dashboard_item`; else the non-field `Invalid scope: X`.
  - `date_from`, `date_to`: on `date_marker`, inclusive; an undated annotation never matches. A bad one answers `Invalid
    date range: date_from must be a valid ISO 8601 date`; reversed ones `Invalid date range: date_from must be before
    date_to`.
  - `hidden_in_user_interface`: `true`, `1`, `yes` (any case) keep the hidden ones; any other value keeps the rest.
  - `search`: words of `content`, each must appear (case folded for ASCII letters); `"quoted phrases"` are one word and
    commas split words.

### 2.4 A deleted insight or dashboard

An annotation scoped to an insight or a dashboard that is deleted is hidden from the list, retrieve and update until
the parent is restored. `project` and `organization` ones that name a deleted parent stay visible.

## 3. The portal

- **Markers.** A trends line chart on the Trends page, a saved insight's page and a dashboard tile shows the annotations
  of its range as round markers on its axis: `project` and `organization` ones everywhere, `dashboard` ones on that
  dashboard's tiles and on an insight's page when the insight is on it, `dashboard_item` ones on that insight. Hidden
  ones show nowhere. Annotations are grouped by day for week and longer intervals, by the interval's unit otherwise,
  and a marker between two points stands between them. A marker is a button (`Annotation on Dec 4, 2026: Shipped v2`)
  whose tooltip, on hover and on focus, lists the notes and who made them.
- **Adding from a chart.** "Add annotation" under the chart, or a click on a point, opens a form: the date (one of the
  chart's points), where it shows (this insight, this dashboard, this project, every project) and the note.
- **The list.** The project's Annotations tab lists them newest first, filtered by scope and searched, and adds, edits
  and deletes them; an edit sends only what changed.
- A new chart page adds the markers by passing its `interval` to `TrendsChart` inside `AnnotationsPlace` with the
  insight and dashboard it stands for.

## 4. Storage

`annotations`: `id` (key), `project_id`, `organization_id`, `content`, `date_marker_ms` (null), `scope`, `insight_id`,
`dashboard_id`, `emoji`, `creation_type`, `hidden_in_user_interface` (null), `deleted`, `created_by`, `created_at_ms`,
`updated_at_ms`. Indexes `(project_id, deleted, date_marker_ms, id)` and `(project_id, scope, deleted,
date_marker_ms, id)`: the list reads its own project's annotations through the first and each other project's
`organization` ones through the second, undated and dated ones as two index-ordered reads merged in order, so no
statement sorts or scans. A list costs the count of the matching annotations (at most 10,000 a project: 25 to 50 ms
cold, measured on 10,000) and `offset + limit` keys; nothing reads events, and intake is unchanged.

## 5. Limits

| What | At most |
|---|---|
| `content` | 8,192 characters (PostHog's) |
| `emoji` | 16 characters (PostHog's) |
| Live annotations a project | 10,000: a create, restore or move past it answers 400 `This project would have 10,001 annotations; a project can have at most 10,000. Delete one first.` (attr null, code `max_annotations`) |
| `limit` | 1,000, cut to it, not refused (PostHog's) |
| `search` | 200 characters and 16 words: `search is 201 characters; it can be at most 200.`, `search has 17 words; it can have at most 16.` (attr `search`, code `max_length`) |

## 6. Differences from PostHog

- `next` and `previous` are relative links; PostHog's are absolute.
- Times keep milliseconds; PostHog keeps microseconds.
- `search` is a `LIKE` per word that folds ASCII case only; PostHog's is PostgreSQL's `icontains`.
- No per-insight or per-dashboard access control: PostHog's `You need viewer access to this {resource} to annotate
  it.` is never answered, since every member sees every insight and dashboard.
- The bounds of §5 that PostHog lacks.

## 7. Not yet

The change feed (`change_feed/`), recording-scoped annotations (deprecated in PostHog), the activity log, access
control by roles, and markers on charts other than trends lines (web vitals, and lifecycle when it is built).
