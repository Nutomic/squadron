-- Squadron Lab chains: base_run_id = the parent run a follow-up run was
-- seeded from; chain_id groups the whole descent (shared by every run in the
-- chain). Runs with neither set are chain roots. Nullable columns: legacy
-- runs and chain roots simply leave both NULL.
ALTER TABLE runs ADD COLUMN base_run_id TEXT;
ALTER TABLE runs ADD COLUMN chain_id TEXT;
