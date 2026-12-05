use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Run {
    pub id: String,
    pub brief: String,
    pub status: String,
    pub n_lanes: i64,
    pub created_at: i64,
    pub judge_verdict: Option<String>,
    pub winner_lane: Option<i64>,
    pub total_cost_usd: Option<f64>,
    pub finished_at: Option<i64>,
    /// Squadron Lab chains: the parent run a follow-up run was seeded from
    /// (None on a chain root).
    pub base_run_id: Option<String>,
    /// Squadron Lab chains: the shared id grouping the whole descent.
    pub chain_id: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Lane {
    pub run_id: String,
    pub idx: i64,
    pub variant_json: String,
    pub sprite_name: Option<String>,
    pub impl_url: Option<String>,
    pub state: String,
    pub revisions: i64,
    /// Track B (self-heal): how many times the lane hard-failed and was
    /// recovered by a fresh-sprite re-run of the implementer phase.
    pub self_heal_attempts: i64,
    pub impl_model: Option<String>,
    pub impl_summary: Option<String>,
    pub impl_files: Option<i64>,
    pub impl_started_at: Option<i64>,
    pub impl_deadline: Option<i64>,
    pub val_model: Option<String>,
    pub val_verdict: Option<String>,
    pub val_summary: Option<String>,
    pub val_quality: Option<f64>,
    pub val_started_at: Option<i64>,
    pub val_deadline: Option<i64>,
    pub val_report_json: Option<String>,
    pub tarball_path: Option<String>,
    pub tokei_json: Option<String>,
    pub screenshot_path: Option<String>,
    pub screenshot_state: Option<String>,
    /// Squadron Lab local lanes: the lane's on-disk copy of the target folder
    /// ($SQUADRON_DATA/runs/<run_id>/lanes/<n>/).
    pub local_path: Option<String>,
    pub console_tail: Option<String>,
    pub cost_usd: Option<f64>,
    pub error: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct LaneEvent {
    pub run_id: String,
    pub lane_idx: i64,
    pub ts: i64,
    pub kind: String,
    pub payload: String,
}
