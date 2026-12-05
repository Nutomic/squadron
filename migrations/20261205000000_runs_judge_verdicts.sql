-- Track C: judge self-consistency. JSON array of per-rep judge winner lane
-- ids over the run's validated lane set (null winner allowed); empty array
-- when the verdict came from the deterministic fallback or the judge phase
-- predates this column. Agreement rate is derivable from this array plus
-- runs.winner_lane, so it is not stored separately.
ALTER TABLE runs ADD COLUMN judge_verdicts_json TEXT NOT NULL DEFAULT '[]';
