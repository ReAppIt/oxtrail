ALTER TABLE "projects" ADD COLUMN "surveys_opt_in" BOOLEAN;
-- #[toasty::breakpoint]
CREATE TABLE "survey_events" (
    "project_id" BLOB NOT NULL,
    "uuid" BLOB NOT NULL,
    "survey_id" BLOB NOT NULL,
    "kind" TEXT NOT NULL,
    "timestamp_ms" INTEGER NOT NULL,
    "distinct_id" TEXT NOT NULL,
    "submission" TEXT NOT NULL,
    "iteration" INTEGER,
    "completed" BOOLEAN,
    "partially_completed" BOOLEAN,
    "answers" TEXT,
    PRIMARY KEY ("project_id", "uuid")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_survey_events_by_project_id_and_survey_id_and_kind_and_timestamp_ms" ON "survey_events" ("project_id", "survey_id", "kind", "timestamp_ms");
-- #[toasty::breakpoint]
CREATE TABLE "surveys" (
    "project_id" BLOB NOT NULL,
    "id" BLOB NOT NULL,
    "name" TEXT NOT NULL,
    "description" TEXT NOT NULL,
    "type" TEXT NOT NULL,
    "questions" TEXT NOT NULL,
    "conditions" TEXT,
    "appearance" TEXT,
    "schedule" TEXT,
    "start_date_ms" INTEGER,
    "end_date_ms" INTEGER,
    "archived" BOOLEAN NOT NULL,
    "responses_limit" INTEGER,
    "enable_partial_responses" BOOLEAN,
    "translations" TEXT,
    "base_language" TEXT,
    "created_by" BLOB,
    "created_at_ms" INTEGER NOT NULL,
    "updated_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "id")
);
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_surveys_by_project_id_and_name" ON "surveys" ("project_id", "name");
-- #[toasty::breakpoint]
CREATE INDEX "index_surveys_by_project_id_and_created_at_ms" ON "surveys" ("project_id", "created_at_ms");
