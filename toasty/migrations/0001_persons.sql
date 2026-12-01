CREATE TABLE "person_distinct_ids" (
    "project_id" BLOB NOT NULL,
    "distinct_id" TEXT NOT NULL,
    "person_id" BLOB NOT NULL,
    PRIMARY KEY ("project_id", "distinct_id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_person_distinct_ids_by_person_id" ON "person_distinct_ids" ("person_id");
-- #[toasty::breakpoint]
CREATE TABLE "people" (
    "id" BLOB NOT NULL,
    "project_id" BLOB NOT NULL,
    "properties" TEXT NOT NULL,
    "is_identified" BOOLEAN NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("id")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_people_by_project_id_and_created_at_ms" ON "people" ("project_id", "created_at_ms");
