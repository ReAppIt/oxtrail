PRAGMA foreign_keys = OFF;
-- #[toasty::breakpoint]
CREATE TABLE "_toasty_new_projects" (
    "id" BLOB NOT NULL,
    "name" TEXT NOT NULL,
    "api_token" TEXT NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    "sentry_number" INTEGER NOT NULL,
    "session_recording_opt_in" BOOLEAN,
    "capture_console_log_opt_in" BOOLEAN,
    "session_recording_retention_period" TEXT,
    "logs_retention_days" INTEGER,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
INSERT INTO "_toasty_new_projects" ("id", "name", "api_token", "created_at_ms", "sentry_number", "session_recording_opt_in", "capture_console_log_opt_in", "session_recording_retention_period", "logs_retention_days") SELECT "id", "name", "api_token", "created_at_ms", "sentry_number", "session_recording_opt_in", "capture_console_log_opt_in", "session_recording_retention_period", "logs_retention_days" FROM "projects";
-- #[toasty::breakpoint]
DROP TABLE "projects";
-- #[toasty::breakpoint]
ALTER TABLE "_toasty_new_projects" RENAME TO "projects";
-- #[toasty::breakpoint]
PRAGMA foreign_keys = ON;
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_projects_by_sentry_number" ON "projects" ("sentry_number");
-- #[toasty::breakpoint]
-- Added by hand: the rebuild above drops this index and Toasty's generator doesn't put it back.
CREATE UNIQUE INDEX "index_projects_by_api_token" ON "projects" ("api_token");
-- #[toasty::breakpoint]
CREATE TABLE "event_definitions" (
    "id" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "name" TEXT NOT NULL,
    "created_at_ms" INTEGER,
    "last_seen_at_ms" INTEGER,
    "description" TEXT,
    "tags" TEXT NOT NULL,
    "verified" BOOLEAN NOT NULL,
    "verified_at_ms" INTEGER,
    "verified_by" BLOB,
    "hidden" BOOLEAN NOT NULL,
    "updated_at_ms" INTEGER,
    "updated_by" BLOB,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_event_definitions_by_project_id" ON "event_definitions" ("project_id");
-- #[toasty::breakpoint]
CREATE TABLE "event_properties" (
    "project_id" BLOB NOT NULL,
    "event" TEXT NOT NULL,
    "property" TEXT NOT NULL,
    PRIMARY KEY ("project_id", "event", "property")
);
-- #[toasty::breakpoint]
CREATE TABLE "backfills" (
    "name" TEXT NOT NULL,
    "after" BLOB,
    "done" BOOLEAN NOT NULL,
    PRIMARY KEY ("name")
);
-- #[toasty::breakpoint]
CREATE TABLE "property_definitions" (
    "id" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "kind" INTEGER NOT NULL,
    "name" TEXT NOT NULL,
    "property_type" TEXT,
    "description" TEXT,
    "tags" TEXT NOT NULL,
    "verified" BOOLEAN NOT NULL,
    "verified_at_ms" INTEGER,
    "verified_by" BLOB,
    "hidden" BOOLEAN NOT NULL,
    "updated_at_ms" INTEGER,
    "updated_by" BLOB,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_property_definitions_by_project_id_and_kind" ON "property_definitions" ("project_id", "kind");
