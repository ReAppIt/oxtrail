ALTER TABLE "feature_flags" ADD COLUMN "weight" INTEGER;
-- #[toasty::breakpoint]
CREATE TABLE "flag_hash_key_overrides" (
    "project_id" BLOB NOT NULL,
    "person_id" BLOB NOT NULL,
    "feature_flag_key" TEXT NOT NULL,
    "hash_key" TEXT NOT NULL,
    PRIMARY KEY ("project_id", "person_id", "feature_flag_key")
);
