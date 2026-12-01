CREATE TABLE "projects" (
    "id" BLOB NOT NULL,
    "name" TEXT NOT NULL,
    "api_token" TEXT NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_projects_by_api_token" ON "projects" ("api_token");
-- #[toasty::breakpoint]
CREATE TABLE "events" (
    "uuid" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "event" TEXT NOT NULL,
    "distinct_id" TEXT NOT NULL,
    "timestamp_ms" INTEGER NOT NULL,
    "received_at_ms" INTEGER NOT NULL,
    "properties" TEXT NOT NULL,
    "ip" TEXT,
    PRIMARY KEY ("uuid")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_events_by_project_id_and_timestamp_ms" ON "events" ("project_id", "timestamp_ms");
