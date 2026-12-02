ALTER TABLE "property_definitions" ADD COLUMN "group_type_index" INTEGER;
-- #[toasty::breakpoint]
CREATE TABLE "group_types" (
    "project_id" BLOB NOT NULL,
    "group_type_index" INTEGER NOT NULL,
    "group_type" TEXT NOT NULL,
    "name_singular" TEXT,
    "name_plural" TEXT,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "group_type_index")
);
-- #[toasty::breakpoint]
CREATE TABLE "groups" (
    "project_id" BLOB NOT NULL,
    "group_type_index" INTEGER NOT NULL,
    "group_key" TEXT NOT NULL,
    "properties" TEXT NOT NULL,
    "created_at_ms" INTEGER NOT NULL,
    PRIMARY KEY ("project_id", "group_type_index", "group_key")
);
-- #[toasty::breakpoint]
CREATE INDEX "index_groups_by_project_id_and_group_type_index_and_created_at_ms" ON "groups" ("project_id", "group_type_index", "created_at_ms");
