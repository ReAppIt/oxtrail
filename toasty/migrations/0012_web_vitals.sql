ALTER TABLE "projects" ADD COLUMN "autocapture_web_vitals_allowed_metrics" TEXT;
-- #[toasty::breakpoint]
ALTER TABLE "projects" ADD COLUMN "autocapture_web_vitals_opt_in" BOOLEAN;
