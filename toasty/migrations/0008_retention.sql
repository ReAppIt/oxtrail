ALTER TABLE "projects" ADD COLUMN "session_recording_retention_period" TEXT;
-- #[toasty::breakpoint]
ALTER TABLE "projects" ADD COLUMN "logs_retention_days" INTEGER;
-- #[toasty::breakpoint]
ALTER TABLE "recordings" ADD COLUMN "retention_period_days" INTEGER;
