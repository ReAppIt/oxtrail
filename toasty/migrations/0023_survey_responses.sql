ALTER TABLE "surveys" ADD COLUMN "submissions" INTEGER;
-- #[toasty::breakpoint]
CREATE TABLE "survey_submissions" (
    "project_id" BLOB NOT NULL,
    "survey_id" BLOB NOT NULL,
    "submission" TEXT NOT NULL,
    "latest_ms" INTEGER NOT NULL,
    "latest_uuid" BLOB NOT NULL,
    "sent" BOOLEAN NOT NULL,
    PRIMARY KEY ("project_id", "survey_id", "submission")
);
-- #[toasty::breakpoint]
CREATE TABLE "survey_archived_responses" (
    "project_id" BLOB NOT NULL,
    "survey_id" BLOB NOT NULL,
    "response_uuid" BLOB NOT NULL,
    "archived_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "survey_id", "response_uuid")
);
-- #[toasty::breakpoint]
-- Added by hand: every stored submission with a response, with its latest response's time and uuid (the greatest at that time) in one pass.
INSERT INTO "survey_submissions" ("project_id", "survey_id", "submission", "latest_ms", "latest_uuid", "sent") SELECT "project_id", "survey_id", "submission", max("timestamp_ms"), unhex(substr(max(CASE WHEN "timestamp_ms" < 0 THEN '0' ELSE '1' END || printf('%016X', "timestamp_ms") || hex("uuid")), 18)), max("kind" = 'sent') FROM "survey_events" WHERE "kind" = 'sent' OR "kind" IN ('dismissed', 'abandoned') AND "partially_completed" GROUP BY "project_id", "survey_id", "submission";
-- #[toasty::breakpoint]
-- Added by hand: each survey's sent submissions, which its responses limit counts.
UPDATE "surveys" SET "submissions" = nullif((SELECT count(*) FROM "survey_submissions" s WHERE s."project_id" = "surveys"."project_id" AND s."survey_id" = "surveys"."id" AND s."sent"), 0);
