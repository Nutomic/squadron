use std::time::Duration;

#[derive(Debug, Clone)]
pub struct PipelineConfig {
    pub n_lanes: usize,
    pub max_running_slots: usize,
    pub impl_deadline: Duration,
    pub val_deadline: Duration,
    pub judge_deadline: Duration,
    /// Track A: the TOTAL wall-clock budget for one lane across every phase
    /// (implementer attempts, revision passes, validator attempts, requeue
    /// waits). Checked before each NEW phase starts — a running phase is
    /// never aborted mid-flight; only pre-empted before it begins. Exhausting
    /// the budget stops the lane with the fixed error "lane budget
    /// exhausted" (excluded from the judge set, same path as the other stop
    /// conditions).
    pub lane_total_deadline: Duration,
    pub retries_per_lane: usize,
    /// Track B (self-heal): after the existing retry budgets are exhausted, a
    /// hard-failed lane gets this many recovery attempts — each resets the
    /// lane's folder copy and re-runs the implementer phase with the failure
    /// context injected as DATA. Review-loop stops (no progress / revision
    /// cap) and the lane-total budget stop are never self-healed.
    pub self_heal_attempts: usize,
    /// Squadron Lab data root (`SQUADRON_DATA`): squadron.db,
    /// `runs/<run_id>/lanes/<n>/` folder copies, artifacts, screenshots.
    pub data_dir: std::path::PathBuf,
    /// Test/fixture mode: offline smoke runs (no network probes, placeholder
    /// screenshots, the test-only local command executor available).
    pub test_mode: bool,
    /// Track C: judge self-consistency — how many times the PRIMARY judge
    /// rung independently judges the same validated lane set. Rep 1 keeps
    /// the full ladder (TextOnly fallback); the first rep whose verdict
    /// passes the gate + injection scan is the operative verdict. Every rep
    /// that gates counts toward the persisted agreement rate.
    pub judge_reps: usize,
    /// Implementer model (config key `model`, from the SQLite settings).
    pub impl_model: String,
    /// Validator model (config key `validator_model`) — a DIFFERENT model
    /// than the implementer: same-model self-review is a rubber stamp.
    pub validator_model: String,
    /// Optional mixed judge reps (config key `judge_models`, comma list).
    /// Saved by the settings panel now; consumed by the judge-consensus
    /// rewiring in a later step. Empty = the configured judge model only.
    pub judge_models: Vec<String>,
}

/// Wave D: global default for concurrent lanes. Env-overridable.
pub const DEFAULT_MAX_CONCURRENT_LANES: usize = 8;

pub fn max_concurrent_lanes_from_env() -> usize {
    match std::env::var("SQUADRON_MAX_CONCURRENT_LANES") {
        Ok(v) => match v.trim().parse::<usize>() {
            Ok(n) if (1..=10).contains(&n) => n,
            _ => DEFAULT_MAX_CONCURRENT_LANES,
        },
        Err(_) => DEFAULT_MAX_CONCURRENT_LANES,
    }
}

impl PipelineConfig {
    pub fn validate_n(n: usize) -> Result<(), String> {
        // 2 is the validation mini-swarm size (spec: Defaults).
        if !(2..=10).contains(&n) {
            return Err("n_lanes must be in range 2..=10".to_owned());
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        Self::validate_n(self.n_lanes)?;
        if self.max_running_slots == 0 || self.max_running_slots > 10 {
            return Err("max_running_slots must be in 1..=10".to_owned());
        }
        if self.judge_reps == 0 || self.judge_reps > 10 {
            return Err("judge_reps must be in range 1..=10".to_owned());
        }
        Ok(())
    }
}

impl Default for PipelineConfig {
    fn default() -> Self {
        Self {
            n_lanes: 8,
            max_running_slots: DEFAULT_MAX_CONCURRENT_LANES,
            impl_deadline: Duration::from_secs(10 * 60),
            val_deadline: Duration::from_secs(6 * 60),
            judge_deadline: Duration::from_secs(15 * 60),
            lane_total_deadline: Duration::from_secs(20 * 60),
            retries_per_lane: 1,
            self_heal_attempts: 1,
            data_dir: std::path::PathBuf::from("/data"),
            test_mode: false,
            judge_reps: 3,
            // Defaults until the settings panel writes the SQLite config:
            // the lab plan's model defaults (flash variants).
            impl_model: llm_gateway::IMPLEMENTER_MODEL.to_owned(),
            validator_model: llm_gateway::VALIDATOR_MODEL.to_owned(),
            judge_models: Vec::new(),
        }
    }
}

pub fn ms_after(base: i64, dur: Duration) -> i64 {
    base + dur.as_millis() as i64
}
