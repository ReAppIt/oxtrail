ALTER TABLE "projects" ADD COLUMN "sentry_number" INTEGER;
-- #[toasty::breakpoint]
CREATE TABLE "error_fingerprints" (
    "project_id" BLOB NOT NULL,
    "fingerprint" TEXT NOT NULL,
    "issue_id" BLOB NOT NULL,
    "first_seen_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "fingerprint")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_error_fingerprints_by_issue_id" ON "error_fingerprints" ("issue_id");
-- #[toasty::breakpoint]
CREATE TABLE "error_issues" (
    "id" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "name" TEXT,
    "description" TEXT,
    "status" TEXT NOT NULL,
    "severity" TEXT,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_error_issues_by_project_id" ON "error_issues" ("project_id");
