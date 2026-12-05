-- F40: calibration/leaderboard read hot paths.
-- idx_lanes_val_model: validator_calibration groups lanes by val_model
-- (the IS NOT NULL probe + group key).
-- idx_runs_status_winner: both the leaderboard and the calibration query
-- filter terminal judged runs by (status, winner_lane).
CREATE INDEX idx_lanes_val_model ON lanes(val_model);
CREATE INDEX idx_runs_status_winner ON runs(status, winner_lane);
