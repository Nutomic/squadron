-- Track B (lane self-heal): count the self-heal re-runs per lane so the
-- dashboard can show that a hard-failed lane recovered. The pipeline
-- increments the counter each time it re-runs the implementer phase on a
-- fresh sprite with the failure context injected.
ALTER TABLE lanes ADD COLUMN self_heal_attempts INTEGER NOT NULL DEFAULT 0;
