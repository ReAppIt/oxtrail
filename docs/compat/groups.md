# Groups

Taken from PostHog's ingestion (`nodejs/src/ingestion/common/steps/event-processing/groups.ts`,
`nodejs/src/ingestion/common/groups/group-update.ts`, `nodejs/src/common/groups/group-type-manager.ts`), its groups
API (`products/groups/backend/presentation/views.py`, `products/groups/backend/logic/property_definitions.py`,
`posthog/models/group_type_mapping.py`) and its MCP server's group tools (`services/mcp`: `groups-types-list`,
`groups-list`, `groups-find`, `groups-create`, `groups-update-property`, `groups-delete-property`), all MIT, read on
2026-12-01 at `5519d05`. Oxtrail's code: `src/groups/mod.rs`, `src/groups/api.rs`, the group step in
`src/intake/writer.rs`, `src/definitions.rs`, and the group reads in `src/query/`. Checked by `tests/groups.rs`,
`tests/e2e/28-groups.spec.ts` (posthog-node's `groupIdentify` and `groups`), and PostHog's MCP server in
`tests/mcp`.

## 1. Group types

- A project has at most five group types, at indexes 0 to 4. A type takes the smallest free index the first time an
  event with person processing names it: in `$groups`, or as the `$group_type` of a `$groupidentify` whose
  `$group_set` is an object. The type's `created_at` is that event's time.
- A sixth type, or a name longer than 400 characters, takes no index; its events keep `$groups` as sent.
- Several new types in one event take their indexes in their names' order (see the differences below).

## 2. What events do

- An event with person processing whose `$groups` is an object gets `$group_<index>` for each type with an index:
  the key as text (a number in decimal, NUL replaced with U+FFFD). An empty, null, or other key, or one longer than
  400 characters, sets nothing and gives its type no index.
- An event without person processing (`$process_person_profile: false`) keeps `$groups` and gets no
  `$group_<index>`; its types get no index.
- `$groupidentify` reads `$group_type`, `$group_key` (at most 400 characters) and `$group_set`:
  - with `$group_set` an object, it creates the group with those properties, or sets each one the group lacks or
    holds with another value; the group's `created_at` becomes the earliest such event's time, never later than
    now. A set arriving after a newer one still applies, as in PostHog;
  - without `$group_set` (absent or null), a group of a type that has an index is created with no properties, and
    a type without one gets none;
  - a `$group_set` that is neither null nor an object drops the event (PostHog's `invalid_group_set`);
  - without a type or key the event is stored and changes no group.
- A group's properties are at most **655,360 bytes** of JSON, the persons' limit ([persons.md](persons.md) §4): a
  `$group_set` that would take them past it isn't applied, and its event is stored.
- `$group_set`'s keys define group property definitions of the type: `Boolean` for `true`/`false` or their text,
  `Numeric` for numbers, `String` otherwise; a `$group_set` of more than 10,000 keys defines none, as an event with
  too many properties gets none ([definitions.md](definitions.md)). Its event still defines only its name.
- The writer applies all this in the transaction that stores the batch, each event's group step in a savepoint, so a
  failed group update never costs the event. Like PostHog's batch-writing group store, it reads each group a
  transaction changes once, applies its events' sets in order, and writes it once when the transaction ends.

## 3. The API

Under `/api/projects/:id/`; errors as in [definitions.md](definitions.md) §4.

- `GET groups_types/`: the types by index, each `{group_type, group_type_index, name_singular, name_plural,
  detail_dashboard, default_columns, created_at}`.
- `PATCH groups_types/update_metadata/` with a list (or `{"updates": [...]}`) of at most five `{group_type_index,
  name_singular?, name_plural?}`: the names given change (null clears one; at most 400 characters); answers the list.
- `DELETE groups_types/:index/`: 204, or 404 `Group type not found`. It removes the type only, as PostHog's does:
  its groups stay under the index, and the next new type takes it.
- `GET groups/?group_type_index=` (required: 400 `You must pass ?group_type_index= in this URL.`): `{next,
  previous, results}`, newest first (by `created_at`, then key, descending), 100 a page. `next` carries PostHog's
  `cursor`, base64url of `{"c": created_at in µs, "k": key}`. `group_key` keeps keys containing it, `search` groups
  whose properties' JSON contains it or whose key is it, both in any case.
- `POST groups/` (201) `{group_type_index, group_key, group_properties?}`; 400 `A group with this key already
  exists`, and 400 on a `group_type_index` outside 0 to 4 (`Ensure this value is greater than or equal to 0.`,
  `… less than or equal to 4.`) or `group_properties` past 655,360 bytes of JSON (`Group properties can't be larger
  than 655360 bytes of JSON.`). Its properties define group property definitions.
- `GET groups/find/?group_type_index=&group_key=`: the group with `notebook: null`; 404 `Not found.`.
- `POST groups/update_property/?group_type_index=&group_key=` `{key, value}`: sets one property and defines it;
  400 on `key` (`This field is required and must be a non-empty string.`), a null `value` (`This field is
  required.`), or a `value` that takes the properties past 655,360 bytes (attr `value`).
- `POST groups/delete_property/?group_type_index=&group_key=` `{"$unset": name}`: removes it; 400 `Property
  '<name>' does not exist on this group.`. Both changes apply to the group as stored when they run, so a
  `$groupidentify` written meanwhile is kept.
- `GET groups/property_values/?group_type_index=&key=[&value=]`: `{"results": [{name, count}], "refreshing":
  false}`, the 20 most common values of `key` among the type's newest 20,000 groups (most first, then by text);
  `value` keeps those containing it, in any case. A `key` with `"` is a 400.
- A group is `{group_type_index, group_key, group_properties, created_at}`.
- `GET property_definitions/?type=group&group_type_index=` lists the type's properties; `type=group` without an index
  and an index with another type are 400s, as in PostHog.
- `GET events/?properties=` takes PostHog's property filters as a JSON list, so `[{"key": "$group_0", "value":
  "acme", "type": "event"}]` lists a group's events.

## 4. Queries

- Trends: `math: "unique_group"` with `math_group_type_index` counts distinct groups (a 400 without the index);
  `dau`, `weekly_active` and `monthly_active` with `math_group_type_index` count groups instead of persons.
- Funnels and retention: `aggregation_group_type_index` makes the group the actor.
- Whenever groups are counted, events without a group of the type (no or an empty `$group_<index>`) are left out,
  on both of retention's sides too.
- A property filter `{"type": "group", "key", "group_type_index", …}` and a breakdown with `breakdown_type: "group"`
  and `breakdown_group_type_index` (or a `breakdowns` item's `group_type_index`) read the current properties of the
  event's group, in trends, funnels, retention, web analytics, web vitals, recordings' event filters and the events
  list. `$group_key` is the key itself.

## 5. Dashboard

A Groups tab lists each type's groups with a search, and a group's page shows its properties and its events of the
last 24 hours, as PostHog's group page does by default; a Time control widens that to 7, 30 or 90 days. A type is
named by its `name_plural` or, as PostHog does, the type with "(s)" ("company(s)"), on the tab, the group page
and a trend's "Unique <type>" measure.

## Differences from PostHog

- Intake parses an event's properties into a map sorted by key, so several types new in the same event take indexes
  in their names' order; PostHog takes them in the order the event lists them. Across events, the first seen takes
  the next index in both.
- Group property definitions from `$groupidentify` take their type from the value only, as PostHog's API does for
  its own changes; PostHog's ingestion detects them as it does event properties, `DateTime` included.
- A number used as a key is written as `serde_json` writes it, which differs from JavaScript for floats such as
  `1e21`.
- Group properties stop at 655,360 bytes and `$groups` keys at 400 characters; PostHog has neither limit at ingestion.
- The web vitals path breakdown applies group filters; PostHog's keeps only event, person and cohort filters.
- `POST groups/` refuses a `group_type_index` outside 0 to 4; PostHog's takes any integer.
- `property_values` counts the type's newest 20,000 groups and each value as it reads now; PostHog's counts every
  group by its latest value.
- `next` is a path on Oxtrail rather than a full URL, and `previous` is always null.
- There are no group notebooks, detail dashboards or default columns (`notebook`, `detail_dashboard` and
  `default_columns` are null), and none of `groups/related/`, `groups/activity/`, `groups_types/set_default_columns/`
  or `groups_types/create_detail_dashboard/`.
- PostHog's `update_property` and `delete_property` also send internal events (such as `$delete_group_property`) and
  log activity; Oxtrail changes the stored group only.
