DROP INDEX "index_error_fingerprints_by_issue_id";
-- #[toasty::breakpoint]
ALTER TABLE "error_fingerprints" ADD COLUMN "id" BLOB;
-- #[toasty::breakpoint]
-- Added by hand: every existing fingerprint gets an id.
UPDATE "error_fingerprints" SET "id" = randomblob(16) WHERE "id" IS NULL;
-- #[toasty::breakpoint]
CREATE INDEX "index_error_fingerprints_by_project_id_and_first_seen_ms" ON "error_fingerprints" ("project_id", "first_seen_ms");
-- #[toasty::breakpoint]
CREATE UNIQUE INDEX "index_error_fingerprints_by_project_id_and_id" ON "error_fingerprints" ("project_id", "id");
-- #[toasty::breakpoint]
CREATE INDEX "index_error_fingerprints_by_project_id_and_issue_id" ON "error_fingerprints" ("project_id", "issue_id");
-- #[toasty::breakpoint]
DROP INDEX "index_error_issues_by_project_id";
-- #[toasty::breakpoint]
ALTER TABLE "error_issues" ADD COLUMN "resolved_until" TEXT;
-- #[toasty::breakpoint]
ALTER TABLE "error_issues" ADD COLUMN "resolved_at_ms" INTEGER;
-- #[toasty::breakpoint]
ALTER TABLE "error_issues" ADD COLUMN "latest_release_created_at_ms" INTEGER;
-- #[toasty::breakpoint]
ALTER TABLE "error_issues" ADD COLUMN "latest_release_id" BLOB;
-- #[toasty::breakpoint]
ALTER TABLE "error_issues" ADD COLUMN "first_seen_ms" INTEGER;
-- #[toasty::breakpoint]
CREATE INDEX "index_error_issues_by_project_id_and_created_at_ms_and_id" ON "error_issues" ("project_id", "created_at_ms", "id");
-- #[toasty::breakpoint]
-- Added by hand: every existing issue gets the first sighting of its fingerprints.
UPDATE "error_issues" SET "first_seen_ms" = (SELECT min(f."first_seen_ms") FROM "error_fingerprints" f INDEXED BY "index_error_fingerprints_by_project_id_and_issue_id" WHERE f."project_id" = "error_issues"."project_id" AND f."issue_id" = "error_issues"."id");
-- #[toasty::breakpoint]
CREATE TABLE "error_issue_assignments" (
    "project_id" BLOB NOT NULL,
    "issue_id" BLOB NOT NULL,
    "user_id" BLOB NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "issue_id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_error_issue_assignments_by_project_id_and_user_id" ON "error_issue_assignments" ("project_id", "user_id");
