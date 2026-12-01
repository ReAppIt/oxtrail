CREATE TABLE "log_records" (
    "uuid" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "timestamp_us" INTEGER NOT NULL,
    "observed_us" INTEGER NOT NULL,
    "body" TEXT NOT NULL,
    "severity_text" TEXT NOT NULL,
    "severity_number" INTEGER NOT NULL,
    "service_name" TEXT NOT NULL,
    "attributes" TEXT NOT NULL,
    "resource_attributes" TEXT NOT NULL,
    "resource_fingerprint" TEXT NOT NULL,
    "instrumentation_scope" TEXT NOT NULL,
    "event_name" TEXT NOT NULL,
    "trace_id" TEXT NOT NULL,
    "span_id" TEXT NOT NULL,
    PRIMARY KEY ("uuid")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_log_records_by_project_id_and_timestamp_us" ON "log_records" ("project_id", "timestamp_us");
