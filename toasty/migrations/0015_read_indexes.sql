DROP INDEX "index_events_by_project_id_and_timestamp_ms";
-- #[toasty::breakpoint]
CREATE INDEX "index_events_by_project_id_and_event_and_timestamp_ms_and_uuid_and_distinct_id" ON "events" ("project_id", "event", "timestamp_ms", "uuid", "distinct_id");
-- #[toasty::breakpoint]
CREATE INDEX "index_events_by_project_id_and_distinct_id_and_timestamp_ms_and_uuid" ON "events" ("project_id", "distinct_id", "timestamp_ms", "uuid");
-- #[toasty::breakpoint]
CREATE INDEX "index_events_by_project_id_and_timestamp_ms_and_uuid" ON "events" ("project_id", "timestamp_ms", "uuid");
-- #[toasty::breakpoint]
DROP INDEX "index_log_records_by_project_id_and_timestamp_us";
-- #[toasty::breakpoint]
CREATE INDEX "index_log_records_by_project_id_and_timestamp_us_and_uuid_and_severity_text_and_service_name" ON "log_records" ("project_id", "timestamp_us", "uuid", "severity_text", "service_name");
