use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;

use orchestrator::{
    AgentMode, LaneQueue, PipelineConfig, PipelineCtx, RunRequest, ScreenshotQueue, SlotSemaphore,
    SseHub,
};
use serde_json::Value;
use store::{Run, Store};
use tokio::sync::RwLock;

use crate::lifecycle::LaneManager;
use crate::ratelimit::{RunLimiter, RunLimits};

#[derive(Clone)]
pub struct AppState {
    pub store: Store,
    pub screenshots: ScreenshotQueue,
    pub config: PipelineConfig,
    pub slots: SlotSemaphore,
    /// Wave D: the process-wide FIFO lane-slot queue; queued runs are
    /// promoted as global lane slots free.
    pub lane_queue: Arc<LaneQueue>,
    pub hubs: Arc<RwLock<HashMap<String, SseHub>>>,
    pub fixtures: bool,
    pub static_dir: PathBuf,
    pub launch_pipeline: bool,
    /// F24: the agent mode used by the case-driven entries
    /// (`start_pipeline_cases` and the startup queued-run pickup). Always the
    /// real mode in production; overridable for tests (the mode is not
    /// persisted, so a picked-up run can only resume with the state's own
    /// mode).
    pub pipeline_harness: AgentMode,
    /// Review F3: bounded anonymous run creation (per-IP + process caps).
    pub limiter: RunLimiter,
    /// Decision 7: the lane-server lifecycle manager (lazy start, TTL cull,
    /// /proc port registration, restarts-on-demand). Viewed/proxied lane
    /// servers register here.
    pub lanes: Arc<LaneManager>,
    /// Polled-fragment dedup: the last body hash served per fragment key.
    /// Per-app-instance (not global) so tests stay isolated; unchanged
    /// fragments answer 204 and htmx skips the swap.
    pub fragment_cache: Arc<std::sync::Mutex<HashMap<String, u64>>>,
}

impl AppState {
    pub fn new(store: Store, config: PipelineConfig) -> Self {
        // The screenshot queue shares the hub registry so thumbnail state
        // changes broadcast to live SSE subscribers (audit R3 finding 3).
        let hubs: Arc<RwLock<HashMap<String, SseHub>>> = Arc::new(RwLock::new(HashMap::new()));
        let screenshots = ScreenshotQueue::with_data_dir_hubs(
            store.clone(),
            config.test_mode,
            config.data_dir.clone(),
            Some(hubs.clone()),
        );
        let slots = SlotSemaphore::new(config.max_running_slots);
        let lane_queue = Arc::new(LaneQueue::new());
        orchestrator::queue::spawn_dispatcher(lane_queue.clone());
        // F24: the case-driven entries default to the state's real agent mode.
        let pipeline_harness = AgentMode::Real;
        Self {
            store,
            screenshots,
            config,
            slots,
            lane_queue,
            hubs,
            fixtures: false,
            static_dir: crate::static_dir(),
            launch_pipeline: true,
            pipeline_harness,
            limiter: RunLimiter::new(RunLimits::from_env()),
            lanes: Arc::new(LaneManager::new()),
            fragment_cache: Arc::new(std::sync::Mutex::new(HashMap::new())),
        }
    }

    /// The machine LLM client built from the SQLite config (base_url +
    /// api_key). Reading config in the app replaces the old env/secret
    /// lookups; None in dev/test without config — the judge then falls back
    /// to the deterministic verdict.
    pub async fn machine_llm(&self) -> Option<Arc<llm_gateway::MachineLlmClient>> {
        let base_url = self
            .store
            .get_config("base_url")
            .await
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())?;
        let api_key = self
            .store
            .get_config("api_key")
            .await
            .ok()
            .flatten()
            .filter(|v| !v.trim().is_empty())?;
        Some(Arc::new(llm_gateway::MachineLlmClient::new(
            api_key,
            crate::settings::normalize_completions_url(&base_url),
        )))
    }

    pub fn with_fixtures(mut self, fixtures: bool) -> Self {
        self.fixtures = fixtures;
        self
    }

    pub fn with_static_dir(mut self, dir: PathBuf) -> Self {
        self.static_dir = dir;
        self
    }

    pub fn without_pipeline(mut self) -> Self {
        self.launch_pipeline = false;
        self
    }

    /// TEST-ONLY agent-mode override for the case-driven entries (the confirm
    /// path and the queued-run pickup always run the real mode in
    /// production). Never constructed from untrusted input.
    pub fn with_pipeline_harness(mut self, harness: AgentMode) -> Self {
        self.pipeline_harness = harness;
        self
    }

    pub fn real_harness(&self) -> AgentMode {
        AgentMode::Real
    }

    pub async fn get_hub(&self, run_id: &str) -> Option<SseHub> {
        self.hubs.read().await.get(run_id).cloned()
    }

    pub async fn start_pipeline(
        &self,
        brief: String,
        n_lanes: usize,
        harness: AgentMode,
        target_dir: Option<PathBuf>,
    ) -> Result<Run, String> {
        PipelineConfig::validate_n(n_lanes)?;
        if !self.launch_pipeline {
            return self.create_queued_run(&brief, n_lanes).await;
        }
        let ctx = self.build_ctx().await;
        orchestrator::start_run(
            ctx,
            RunRequest {
                brief,
                n_lanes,
                harness,
                target_dir,
            },
        )
        .await
    }

    /// F24: case-driven start for the confirm dialog — the SUBMITTED (edited)
    /// cases drive the pipeline, with no decomposition in between. Builds the
    /// same context as `start_pipeline` and enters the same execution
    /// machinery (`orchestrator::start_run_cases`): run row + one lane per
    /// case, slot-accounted (fits → lanes start; otherwise the run is queued
    /// for FIFO promotion). Without the pipeline (dev/test), rows-only
    /// persistence of the submitted cases — the old confirm behavior.
    pub async fn start_pipeline_cases(
        &self,
        brief: String,
        cases: Vec<Value>,
        target_dir: Option<PathBuf>,
    ) -> Result<Run, String> {
        let harness = self.pipeline_harness.clone();
        self.start_pipeline_cases_with_harness(brief, cases, harness, target_dir)
            .await
    }

    /// TEST-ONLY agent-mode override for `start_pipeline_cases` (the web
    /// confirm always uses the real mode). Never constructed from untrusted
    /// input.
    pub async fn start_pipeline_cases_with_harness(
        &self,
        brief: String,
        cases: Vec<Value>,
        harness: AgentMode,
        target_dir: Option<PathBuf>,
    ) -> Result<Run, String> {
        if cases.is_empty() {
            return Err("at least one case is required".to_owned());
        }
        if !self.launch_pipeline {
            return self.create_queued_run_from_cases(&brief, &cases).await;
        }
        let ctx = self.build_ctx().await;
        orchestrator::start_run_cases(ctx, &brief, cases, harness, target_dir, None).await
    }

    /// Decision 6: a follow-up run seeded from a manually kept lane — one
    /// lane, chained to the seed run, starting from the kept lane's folder
    /// copy. The human override of the judge's winner.
    pub async fn start_chained_run(
        &self,
        brief: String,
        target_dir: PathBuf,
        base_run_id: String,
        chain_id: String,
    ) -> Result<Run, String> {
        let harness = self.pipeline_harness.clone();
        if !self.launch_pipeline {
            return Err("pipeline launch disabled — cannot seed a chained run".to_owned());
        }
        let ctx = self.build_ctx().await;
        orchestrator::start_chained_run(ctx, &brief, harness, target_dir, &base_run_id, &chain_id)
            .await
    }

    /// Shared per-run pipeline context: a fresh SSE hub (registered under the
    /// run id by the pipeline), shared store/LLM/slots/screenshots/queue. The
    /// machine LLM and the model selection are built fresh from the SQLite
    /// config so a settings save applies to the next run without a restart.
    async fn build_ctx(&self) -> Arc<PipelineCtx> {
        let hub = SseHub::new(256);
        Arc::new(PipelineCtx {
            store: self.store.clone(),
            machine_llm: self.machine_llm().await,
            sse: hub,
            screenshots: self.screenshots.clone(),
            config: self.effective_config().await,
            slots: self.slots.clone(),
            hub_registry: Some(self.hubs.clone()),
            lane_queue: Some(self.lane_queue.clone()),
        })
    }

    /// The state's pipeline config with the SQLite config keys applied:
    /// `model` (implementer), `validator_model`, `judge_models` (comma list).
    /// Reading the models here replaces the old hardcoded/env lookups; unset
    /// keys keep the config defaults (the lab's flash variants).
    pub(crate) async fn effective_config(&self) -> PipelineConfig {
        let mut config = self.config.clone();
        if let Ok(all) = self.store.get_all_config().await {
            let clean = |key: &str| -> Option<String> {
                all.get(key)
                    .map(|v| v.trim().to_owned())
                    .filter(|v| !v.is_empty())
            };
            if let Some(model) = clean("model") {
                config.impl_model = model;
            }
            if let Some(model) = clean("validator_model") {
                config.validator_model = model;
            }
            if let Some(list) = clean("judge_models") {
                config.judge_models = list
                    .split(',')
                    .map(|m| m.trim().to_owned())
                    .filter(|m| !m.is_empty())
                    .collect();
            }
        }
        config
    }

    /// F24: crash-safe queue pickup. `LaneQueue` is in-memory, so runs left in
    /// `queued` status by a process restart (crash or deploy) would stay
    /// stranded forever: the DB says queued but nothing re-enqueues them.
    /// Called once at startup, before the server accepts requests: every
    /// DB-queued run is rebuilt into a `QueuedRun` and handed to the FIFO
    /// dispatcher, which promotes it with the same slot accounting as any
    /// freshly queued run (MAX lanes cap respected at promote time). Returns
    /// the number of runs re-enqueued; each is logged.
    pub async fn pickup_queued_runs(&self) -> usize {
        if !self.launch_pipeline {
            return 0;
        }
        let stranded = match self.store.list_queued_runs().await {
            Ok(runs) => runs,
            Err(e) => {
                tracing::warn!("queued-run pickup scan failed: {e}");
                return 0;
            }
        };
        let mut picked = 0usize;
        for run in stranded {
            let lanes = match self.store.list_lanes(&run.id).await {
                Ok(lanes) => lanes,
                Err(e) => {
                    tracing::warn!(
                        "queued-run pickup: skipping run {} (cannot list lanes: {e})",
                        run.id
                    );
                    continue;
                }
            };
            if lanes.is_empty() {
                // Rows were never written (crash between run and lane
                // inserts): nothing to rebuild — leave it queued with a loud
                // log rather than enqueue a run the dispatcher cannot run.
                tracing::warn!(
                    "queued-run pickup: run {} has no lanes; cannot rebuild, leaving it queued",
                    run.id
                );
                continue;
            }
            let ctx = self.build_ctx().await;
            if let Some(reg) = &ctx.hub_registry {
                reg.write().await.insert(run.id.clone(), ctx.sse.clone());
            }
            self.lane_queue.enqueue(orchestrator::queue::QueuedRun {
                ctx,
                run_id: run.id.clone(),
                lanes: lanes.len(),
                harness: self.pipeline_harness.clone(),
                target_dir: None,
                decompose_cost: None,
            });
            tracing::info!(
                "queued-run pickup: re-enqueued run {} ({} lanes) after restart; waiting for FIFO promotion",
                run.id,
                lanes.len()
            );
            picked += 1;
        }
        picked
    }

    async fn create_queued_run(&self, brief: &str, n_lanes: usize) -> Result<Run, String> {
        let now = store::now_ms();
        let run = self
            .store
            .create_run(brief, n_lanes as i64, now)
            .await
            .map_err(|e| e.to_string())?;
        for idx in 0..n_lanes {
            self.store
                .insert_lane(&run.id, idx as i64, "{}")
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(run)
    }

    /// F24: rows-only persistence of the submitted cases (the
    /// `launch_pipeline = false` dev/test path): the same shape the old
    /// confirm path persisted — one queued lane per case, the case JSON in
    /// `variant_json`.
    async fn create_queued_run_from_cases(
        &self,
        brief: &str,
        cases: &[Value],
    ) -> Result<Run, String> {
        let now = store::now_ms();
        let run = self
            .store
            .create_run(brief, cases.len() as i64, now)
            .await
            .map_err(|e| e.to_string())?;
        for (idx, case) in cases.iter().enumerate() {
            let vjson = serde_json::to_string(case).unwrap_or_else(|_| "{}".to_owned());
            self.store
                .insert_lane(&run.id, idx as i64, &vjson)
                .await
                .map_err(|e| e.to_string())?;
        }
        Ok(run)
    }
}
