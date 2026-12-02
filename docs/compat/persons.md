# Persons: what each event does to them

Taken from PostHog's ingestion (`nodejs/src/ingestion/common/persons/`, `nodejs/src/common/persons/`,
`nodejs/src/common/utils/event.ts` and `db/utils.ts`, MIT), read on 2026-12-01. Oxtrail's code:
`src/persons/mod.rs` (per event, at intake) and `src/persons/store.rs` (in the writer, in event order).

## 1. Event properties first

For every event except `$snapshot` and `$performance_event`, before anything else:

- A top-level `$set`/`$set_once` (v0) merges into `properties.$set`/`$set_once`, the top-level value winning.
- `$os` takes `$os_name`'s value when absent, unless `$is_server: true`.
- Each of these present on the event is copied into `$set` (unless `$set` names it) and, when not null, into
  `$set_once` as `$initial_<name without $>` (unless named): `$app_build`, `$app_name`, `$app_namespace`,
  `$app_version`, `$browser`, `$browser_version`, `$device_type`, `$current_url`, `$pathname`, `$os`, `$os_name`,
  `$os_version`, `$referring_domain`, `$referrer`, `$screen_height`, `$screen_width`, `$viewport_height`,
  `$viewport_width`, `$raw_user_agent`, and the campaign tags `utm_source`, `utm_medium`, `utm_campaign`,
  `utm_content`, `utm_name`, `utm_term`, `gclid`, `gad_source`, `gclsrc`, `dclid`, `gbraid`, `wbraid`, `fbclid`,
  `msclkid`, `twclid`, `li_fat_id`, `mc_cid`, `igshid`, `ttclid`, `rdt_cid`, `irclid`, `_kx`, `epik`, `qclid`,
  `sccid`, `oppref`, `bfcid`.
- `$os_name` then leaves `$set` and `$initial_os_name` leaves `$set_once`; `$initial_os` takes `$os_name` if unset.
  Server events (`$is_server: true`) skip `$os`/`$os_version` and keep the raw `$os_name` keys.

The stored event keeps the resulting `$set`/`$set_once`.

## 2. Person processing on or off

- `$process_person_profile: false` (posthog-js `person_profiles: 'identified_only'` before identify, V1's
  `options.process_person_profile`, placeholder distinct IDs at V1 intake): the event is stored without `$set`,
  `$set_once` and `$unset`, and touches no person. `$identify`, `$create_alias`, `$merge_dangerously` and
  `$groupidentify` sent this way are not stored at all.
- Anything else, including a non-boolean value: on, and `$process_person_profile` is removed from the event.
  `$groupidentify` loses `$set`, `$set_once` and `$unset` but still creates the person, and sets its group's
  properties ([groups.md](groups.md)). Only events with person processing get `$group_<index>` from `$groups`.

A personless event's distinct ID maps to a person later if an `$identify` or alias links it; queries resolve
persons through `person_distinct_ids`, so earlier events follow. The events list's `person_id` filter reads
each of the person's distinct IDs on its own; above 1,000 of them it scans the project instead: the same answer,
slower.

## 3. Merges

`$identify` with `$anon_distinct_id`, or `$create_alias`/`$merge_dangerously` with a truthy `alias`: the other ID
(JavaScript `String()` of the value) is merged into the event's `distinct_id`. Skipped, with the event processed
as a plain one, when both IDs are equal or either is unmergeable: empty after trimming, any case of `anonymous`,
`guest`, `distinctid`, `distinct_id`, `id`, `not_authenticated`, `email`, `undefined`, `true`, `false`; exactly
`[object Object]`, `NaN`, `None`, `none`, `null`, `0`, `undefined`, `$posthog_cookieless`; each also in single or
double quotes; containing NUL; or over 400 characters.

Otherwise the person ends up identified, and:

| Other ID's person | Event ID's person | Result |
| --- | --- | --- |
| none | none | New person for the event ID, with both IDs and the event's `$set_once` + `$set` |
| exists | none | Event ID attached to it; if it was already identified (and not `$merge_dangerously`), a new person for the event ID instead |
| none | exists | Other ID attached to it |
| same person | same person | Nothing to move |
| exists, identified | exists | No merge (unless `$merge_dangerously`) |
| exists | exists | Merged into the event ID's person: other's properties overlaid by its own, earlier `created_at`, all IDs moved, the other deleted |

Then the event's property changes apply to the survivor (not to a person the merge just created).

## 4. Property changes

- A new person gets `{...$set_once, ...$set, $creator_event_uuid}`, `created_at` = the event's timestamp, and the
  ID UUIDv5(`932979b4-65c3-4424-8467-0b66ec27bc22`, `"<project id>:<distinct id>"`) (PostHog uses its integer team
  ID there).
- An existing person: `$set_once` keys it lacks, `$set` values that differ (an object or array always differs, as
  JavaScript's `!==`), and `$unset` keys it has. `$set_once` ignores keys `$set` also names.
- Not written when the only changes are to existing values of these, unless the event is `$identify`,
  `$create_alias`, `$merge_dangerously` or `$set`: `$current_url`, `$pathname`, `$referring_domain`, `$referrer`,
  `$screen_height`, `$screen_width`, `$viewport_height`, `$viewport_width`, `$browser`, `$browser_version`,
  `$device_type`, `$raw_user_agent`, `$os`, `$os_name`, `$os_version`, and the fine-grained `$geoip_*` ones. When
  anything else changes, they're written too.
- `$exception` and `$$heatmap` never change person properties.
- Person properties are at most **655,360 bytes** of JSON, PostHog's `check_properties_size` limit
  (`DEFAULT_PERSON_PROPERTIES_DB_CONSTRAINT_LIMIT_BYTES`): a change that would pass it isn't applied and the event
  is still stored, as PostHog's `person_properties_size_violation` drops the `$set`.

## 5. Where Oxtrail differs

- One writer applies persons in arrival order; PostHog orders by Kafka partition. A failed person update is
  rolled back on its own (a savepoint) and the event is still stored.
- A repeated event uuid is stored once but its person changes apply again (they are idempotent except `$unset`
  around a `$set`).
- The size limit measures the JSON text; PostHog measures Postgres's stored, possibly compressed, `jsonb`, so
  Oxtrail's is the stricter. Past it, an `$identify` still marks the person identified, a new person is created
  without the event's `$set` and `$set_once`, and a merge keeps the survivor's own properties; PostHog rejects
  that whole write. PostHog also trims a person already past the limit to 512 KiB, which can't happen here.
- Not yet: `last_seen_at`, person-merge and size ingestion warnings, and the per-team `$feature_flag_called` personless default (off by default in PostHog too).
