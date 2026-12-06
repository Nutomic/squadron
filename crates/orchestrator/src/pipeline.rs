use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use base64::Engine as _;
use llm_gateway::MachineLlmClient;
use prompts::{
    findings_repeat, gate_and_scan_injections, parse, CaseFulfillment, CaseFulfillmentState,
    GateOptions, ImplementerOutput, JudgeOutput, LaneJudgeContext, Role, ValidatorOutput, Verdict,
};
use serde_json::Value;
use store::{now_ms, Run, Store};
use tokio::sync::OwnedSemaphorePermit;

use crate::agent::{AgentInvocation, AgentOutput};
use crate::artifacts;
use crate::config::{ms_after, PipelineConfig};
use crate::decompose::{self, MAX_DECOMPOSE_CASES};
use crate::evidence;
use crate::judge;
use crate::lane::LaneState;
use crate::lane_dir;
use crate::lane_server;
use crate::queue;
use crate::screenshot::ScreenshotQueue;
use crate::slots::SlotSemaphore;
use crate::snapshot;
use crate::sse::SseHub;
use crate::util;

const MAX_REVISIONS: i64 = 2;

/// Track B: how one lane cycle (implementer phase -> validator/review loop)
/// ended. The classification decides whether a self-heal re-run is allowed:
/// only `HardFail` (infra/harness crashes after the retry budgets) is; the
/// wall-clock budget stop and the review-loop quality stops are terminal.
#[derive(Debug, Clone)]
enum LaneStop {
    /// Track A: the lane-total wall-clock budget ran out (terminal bookkeeping
    /// already done in `stop_lane_budget`). Never self-healed — the budget is
    /// global wall clock, a fresh sprite cannot buy more.
    BudgetExhausted,
    /// Review-loop stop: "no progress, repeated findings" or the revision cap.
    /// A quality verdict about the work, not an infra failure — never
    /// self-healed.
    ReviewLoopStop(String),
    /// Hard infrastructure/harness failure after the retry budgets:
    /// implementer budget exhausted, snapshot failure, validator crash.
    /// Self-healable (fresh folder re-run with failure context).
    HardFail(String),
}

impl LaneStop {
    fn error(&self) -> String {
        match self {
            Self::BudgetExhausted => "lane budget exhausted".to_owned(),
            Self::ReviewLoopStop(e) | Self::HardFail(e) => e.clone(),
        }
    }
}

/// Store/transition errors (lane missing, DB failure) are hard failures:
/// `?` on a `Result<_, String>` inside a lane cycle lands here.
impl From<String> for LaneStop {
    fn from(e: String) -> Self {
        Self::HardFail(e)
    }
}

/// Track B: the failure context injected into the self-heal re-run of the
/// implementer phase — pure DATA (sanitized error, bounded lane-events tail,
/// validator findings when a report exists), packaged by `prompts::retry_prompt`.
#[derive(Debug, Clone)]
struct FailureContext {
    error: String,
    events_tail: String,
    findings: Option<ValidatorOutput>,
}

/// Track B: package the failure context. The events tail reuses the shared
/// truncation helpers (`sanitize_excerpt` per line, `tail_chars` for the
/// bounded whole) — untrusted event payloads stay capped and sanitized.
async fn build_failure_context(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    error: &str,
) -> FailureContext {
    let events_tail = match ctx.store.list_lane_events(run_id, idx).await {
        Ok(events) => {
            let start = events.len().saturating_sub(12);
            let lines: Vec<String> = events[start..]
                .iter()
                .map(|event| {
                    format!(
                        "{}: {}",
                        event.kind,
                        util::sanitize_excerpt(&event.payload, 300)
                    )
                })
                .collect();
            util::tail_chars(&lines.join("\n"), 4096)
        }
        Err(_) => String::new(),
    };
    let findings = ctx
        .store
        .get_lane(run_id, idx)
        .await
        .ok()
        .flatten()
        .and_then(|l| l.val_report_json)
        .and_then(|json| prompts::parse_validator_report(&json));
    FailureContext {
        error: lane_error_message(error),
        events_tail,
        findings,
    }
}

/// Track A: the lane-total budget check — `started_ms` is the lane's run_lane
/// entry time; the budget covers every phase (implementer attempts, revision
/// passes, validator attempts, requeue waits). A phase already running is
/// never aborted mid-flight; the check only pre-empts a phase before it
/// starts.
fn lane_budget_exhausted(started_ms: i64, budget: Duration) -> bool {
    now_ms() - started_ms >= budget.as_millis() as i64
}

/// Track A: the lane-total budget stop path — the same terminal bookkeeping
/// as the other stop conditions (lane error, Failed state, sprite destroyed,
/// best-effort). The lane is excluded from the judge set exactly like them.
async fn stop_lane_budget(ctx: &Arc<PipelineCtx>, run_id: &str, idx: i64) -> Result<(), LaneStop> {
    let error = "lane budget exhausted";
    let _ = ctx
        .store
        .append_lane_event(
            run_id,
            idx,
            now_ms(),
            "log",
            &format!(
                "{error}; lane excluded from judge set (lane total budget: {}ms)",
                ctx.config.lane_total_deadline.as_millis()
            ),
        )
        .await;
    let _ = ctx.store.set_lane_error(run_id, idx, error).await;
    let _ = transition(ctx, run_id, idx, LaneState::Failed).await;
    publish(ctx, run_id).await;
    Err(LaneStop::BudgetExhausted)
}

#[derive(Debug, Clone)]
pub struct PipelineCtx {
    pub store: Store,
    /// The machine LLM client built from the SQLite config (judge, brief
    /// decomposition, and the step-1 agent calls). None in dev/test without
    /// config — the judge falls back to the deterministic verdict.
    pub machine_llm: Option<Arc<MachineLlmClient>>,
    pub sse: SseHub,
    pub screenshots: ScreenshotQueue,
    pub config: PipelineConfig,
    pub slots: SlotSemaphore,
    pub hub_registry:
        Option<std::sync::Arc<tokio::sync::RwLock<std::collections::HashMap<String, SseHub>>>>,
    /// Wave D: the process-wide lane-slot queue. None keeps the pre-queue
    /// behavior (every run starts immediately, lanes block on the semaphore).
    pub lane_queue: Option<Arc<queue::LaneQueue>>,
}

impl PipelineCtx {
    /// Wave D: wake the queue dispatcher after a slot freed (a lane's
    /// implementer or validator session ended). No-op without a queue.
    pub fn notify_slots_free(&self) {
        if let Some(q) = &self.lane_queue {
            q.notify_slots_free();
        }
    }
}

// Lane execution uses the local agent seam (crate::agent): `AgentMode::Real`
// keeps the existing LLM call structure wired to the SQLite config, and
// `AgentMode::Command` is the test-only local fixture executor. Re-exported
// here for the run-start API shape.
pub use crate::agent::AgentMode as HarnessMode;

#[derive(Debug, Clone)]
pub struct RunRequest {
    pub brief: String,
    /// DEPRECATED (Wave B): the brief-decomposition output decides the lane
    /// count; this field is only kept for the API validation contract and
    /// drives the deterministic no-LLM template fallback. Decomposition output
    /// always wins when a machine LLM is available.
    pub n_lanes: usize,
    pub harness: HarnessMode,
    /// Squadron Lab: the web project on disk this run iterates on. Every lane
    /// gets its own copy of this folder (`lane_dir`); None leaves the lane
    /// folder empty (later steps wire the target picker into the UI).
    pub target_dir: Option<std::path::PathBuf>,
}

pub async fn start_run(ctx: Arc<PipelineCtx>, req: RunRequest) -> Result<Run, String> {
    PipelineConfig::validate_n(req.n_lanes)?;
    let created = now_ms();
    let run = ctx
        .store
        .create_run(&req.brief, req.n_lanes as i64, created)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(reg) = &ctx.hub_registry {
        let mut hubs = reg.write().await;
        hubs.insert(run.id.clone(), ctx.sse.clone());
    }

    // Wave B: brief decomposition decides the cases (and so the lane count).
    let (cases, decompose_cost, decompose_log, truncated_from) =
        generate_cases(&ctx, &run.id, &req.brief, req.n_lanes).await;
    // F24: the tail below is THE one execution path — also entered directly
    // with pre-existing cases via `start_run_cases` (confirm dialog).
    launch_run_cases(
        &ctx,
        &run.id,
        &cases,
        req.harness,
        req.target_dir,
        decompose_cost,
        &decompose_log,
        truncated_from,
    )
    .await?;

    ctx.store
        .get_run(&run.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "run missing".to_owned())
}

/// F24: case-driven run start for paths that already hold the FINAL cases —
/// the confirm dialog's submitted (edited) cases, with no decomposition in
/// between. It is the same machinery as the post-decomposition tail of
/// `start_run`: one run row, one queued lane per case, then slot-accounting —
/// lanes that fit start immediately, otherwise the run is enqueued for FIFO
/// promotion (`decompose_cost: None`: no decomposition happened). The lane
/// count is `cases.len()`; the caller owns validation (web confirm enforces
/// the 1..=MAX_WORKERS cap, so the 2..=10 `validate_n` range does NOT apply
/// here — a single-worker submission is valid).
/// Squadron Lab decision 6: a follow-up run seeded from a previous run's
/// manually kept lane. One run row (chained: `base_run_id` = the seed source,
/// `chain_id` = the parent's chain or the parent id when the parent is a
/// root), ONE lane whose folder copy is the kept lane's tree, and the parent
/// brief as the case prompt. The human override replaces the judge's winner
/// choice as the next generation's starting point.
pub async fn start_chained_run(
    ctx: Arc<PipelineCtx>,
    brief: &str,
    harness: HarnessMode,
    target_dir: std::path::PathBuf,
    base_run_id: &str,
    chain_id: &str,
) -> Result<Run, String> {
    if base_run_id.is_empty() || chain_id.is_empty() {
        return Err("seed origin (base_run_id, chain_id) is required".to_owned());
    }
    let created = now_ms();
    let run = ctx
        .store
        .create_chained_run(brief, 1, created, base_run_id, chain_id)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(reg) = &ctx.hub_registry {
        let mut hubs = reg.write().await;
        hubs.insert(run.id.clone(), ctx.sse.clone());
    }
    let cases = vec![serde_json::json!({
        "label": "continued lane",
        "impl_prompt": brief,
    })];
    launch_run_cases(
        &ctx,
        &run.id,
        &cases,
        harness,
        Some(target_dir),
        None,
        &[],
        None,
    )
    .await?;
    ctx.store
        .get_run(&run.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "run missing".to_owned())
}

pub async fn start_run_cases(
    ctx: Arc<PipelineCtx>,
    brief: &str,
    cases: Vec<Value>,
    harness: HarnessMode,
    target_dir: Option<std::path::PathBuf>,
    decompose_cost: Option<f64>,
) -> Result<Run, String> {
    if cases.is_empty() {
        return Err("at least one case is required".to_owned());
    }
    let created = now_ms();
    let run = ctx
        .store
        .create_run(brief, cases.len() as i64, created)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(reg) = &ctx.hub_registry {
        let mut hubs = reg.write().await;
        hubs.insert(run.id.clone(), ctx.sse.clone());
    }
    launch_run_cases(
        &ctx,
        &run.id,
        &cases,
        harness,
        target_dir,
        decompose_cost,
        &[],
        None,
    )
    .await?;
    ctx.store
        .get_run(&run.id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "run missing".to_owned())
}

/// F24: the ONE execution path shared by every case-driven run (decomposed or
/// submitted): persist the lane count + one lane per case, log decomposition
/// diagnostics (if any), then slot-account — lanes that all fit start the
/// pipeline task right away, otherwise the run is enqueued for FIFO
/// promotion. The run row must already exist.
#[allow(clippy::too_many_arguments)] // tail mirrors both callers' needs
async fn launch_run_cases(
    ctx: &Arc<PipelineCtx>,
    run_id: &str,
    cases: &[Value],
    harness: HarnessMode,
    target_dir: Option<std::path::PathBuf>,
    decompose_cost: Option<f64>,
    decompose_log: &[String],
    truncated_from: Option<usize>,
) -> Result<(), String> {
    ctx.store
        .set_run_n_lanes(run_id, cases.len() as i64)
        .await
        .map_err(|e| e.to_string())?;
    for (idx, case) in cases.iter().enumerate() {
        let vjson = serde_json::to_string(case).unwrap_or_else(|_| "{}".to_owned());
        ctx.store
            .insert_lane(run_id, idx as i64, &vjson)
            .await
            .map_err(|e| e.to_string())?;
    }
    // Decomposition diagnostics land on lane 0's event log: no lanes existed
    // while the attempts ran, so retry/fallback notes are appended here.
    for line in decompose_log {
        let _ = ctx
            .store
            .append_lane_event(run_id, 0, now_ms(), "log", line)
            .await;
    }
    if let Some(original) = truncated_from {
        let _ = ctx
            .store
            .append_lane_event(
                run_id,
                0,
                now_ms(),
                "log",
                &format!(
                    "decomposition truncated from {original} to {MAX_DECOMPOSE_CASES} cases (hard cap)"
                ),
            )
            .await;
    }
    // Wave D: run creation counts its lanes against the free lane-slot pool.
    // When all lanes fit, the run proceeds exactly like before (with its lane
    // permits pre-reserved so nothing can overtake it); otherwise the run
    // stays `queued` in the DB and the FIFO dispatcher promotes it later as
    // slots free (lane ends/destroyed → slot freed → dispatcher woken).
    let need = cases.len();
    let mut reservation: Option<Vec<OwnedSemaphorePermit>> = None;
    if let Some(q) = &ctx.lane_queue {
        let capacity = ctx.slots.capacity();
        if need <= capacity {
            match ctx.slots.try_reserve_n(need) {
                Some(reserve) => reservation = Some(reserve),
                None => {
                    // Not enough free slots for every lane: queue the run.
                    let _ = ctx
                        .store
                        .append_lane_event(
                            run_id,
                            0,
                            now_ms(),
                            "log",
                            &format!(
                                "run queued: {need} lanes do not fit {} free lane slots; waiting for FIFO promotion",
                                ctx.slots.available()
                            ),
                        )
                        .await;
                    publish(ctx, run_id).await;
                    q.enqueue(queue::QueuedRun {
                        ctx: ctx.clone(),
                        run_id: run_id.to_owned(),
                        lanes: need,
                        harness,
                        target_dir: target_dir.clone(),
                        decompose_cost,
                    });
                    return Ok(());
                }
            }
        } else if ctx.slots.available() != capacity {
            // An oversized run (more lanes than the pool holds) may only start
            // when the pool is completely free; otherwise queue it the same way.
            let _ = ctx
                .store
                .append_lane_event(
                    run_id,
                    0,
                    now_ms(),
                    "log",
                    &format!(
                        "run queued: {need} lanes exceed the {capacity} slot pool; waiting for a fully free pool",
                    ),
                )
                .await;
            publish(ctx, run_id).await;
            q.enqueue(queue::QueuedRun {
                ctx: ctx.clone(),
                run_id: run_id.to_owned(),
                lanes: need,
                harness,
                target_dir: target_dir.clone(),
                decompose_cost,
            });
            return Ok(());
        }
    }
    ctx.store
        .update_run_status(run_id, "running")
        .await
        .map_err(|e| e.to_string())?;
    publish(ctx, run_id).await;

    let ctx_bg = ctx.clone();
    let run_id_bg = run_id.to_owned();
    let lane_count = cases.len();
    spawn_execute_run(
        ctx_bg,
        run_id_bg,
        lane_count,
        harness,
        target_dir,
        decompose_cost,
        reservation,
    );
    Ok(())
}

/// Wave D: the background pipeline task shared by immediate starts and queue
/// promotions. A pre-judge failure marks the run failed and drops its hub;
/// judge-phase failures are terminalized with a fallback verdict instead (F29).
pub fn spawn_execute_run(
    ctx: Arc<PipelineCtx>,
    run_id: String,
    lane_count: usize,
    harness: HarnessMode,
    target_dir: Option<std::path::PathBuf>,
    decompose_cost: Option<f64>,
    reservation: Option<Vec<OwnedSemaphorePermit>>,
) {
    tokio::spawn(async move {
        if let Err(e) = execute_run(
            ctx.clone(),
            run_id.clone(),
            harness,
            target_dir,
            decompose_cost,
            reservation,
        )
        .await
        {
            let _ = ctx.store.update_run_status(&run_id, "failed").await;
            let ts = now_ms();
            for i in 0..lane_count as i64 {
                let _ = ctx
                    .store
                    .append_lane_event(&run_id, i, ts, "log", &format!("run_failed: {e}"))
                    .await;
            }
            publish(&ctx, &run_id).await;
            drop_hub(&ctx, &run_id).await;
        }
    });
}

/// Wave B: produce the per-lane case values. With a machine LLM the brief
/// decomposition decides the cases; without one the deterministic template
/// fallback keeps the pre-decomposition behavior (requested lane count).
async fn generate_cases(
    ctx: &PipelineCtx,
    run_id: &str,
    brief: &str,
    n_requested: usize,
) -> (Vec<Value>, Option<f64>, Vec<String>, Option<usize>) {
    let Some(llm) = &ctx.machine_llm else {
        let cases = prompts::template_variants(n_requested)
            .into_iter()
            .map(|v| serde_json::to_value(v).unwrap_or(Value::Null))
            .collect::<Vec<Value>>();
        return (cases, Some(0.0), Vec::new(), None);
    };
    let outcome = decompose::decompose_brief(llm, run_id, brief, &ctx.config.impl_model).await;
    (
        outcome.cases,
        outcome.cost,
        outcome.log,
        outcome.truncated_from,
    )
}

async fn execute_run(
    ctx: Arc<PipelineCtx>,
    run_id: String,
    harness: HarnessMode,
    target_dir: Option<std::path::PathBuf>,
    decompose_cost: Option<f64>,
    reservation: Option<Vec<OwnedSemaphorePermit>>,
) -> Result<(), String> {
    let lanes = ctx
        .store
        .list_lanes(&run_id)
        .await
        .map_err(|e| e.to_string())?;
    let _n = lanes.len();

    // Run lanes concurrently, bounded by slot semaphore inside lane execution.
    // Wave D: a queue-promoted run's first attempt per lane uses its
    // pre-reserved permit; retries acquire fresh permits like before. Lanes
    // come back idx-ordered, so the reserved permits map positionally.
    let mut reserved_permits = reservation.map(std::collections::VecDeque::from);
    let mut handles = Vec::new();
    for lane in lanes {
        let ctx2 = ctx.clone();
        let run_id2 = run_id.clone();
        let harness2 = harness.clone();
        let target_dir2 = target_dir.clone();
        let permit = reserved_permits.as_mut().and_then(|q| q.pop_front());
        handles.push(tokio::spawn(async move {
            run_lane(ctx2, run_id2, lane.idx, harness2, target_dir2, permit).await
        }));
    }
    for h in handles {
        let _ = h.await;
    }

    // Judge if at least one lane survived validation (F18, run
    // hS9b9gsiSJKxeAgBcaYcHQ: one failed lane killed a run whose other lane
    // validated fine). Validator fail verdicts and hard-failed lanes stay
    // excluded from the judge set — but the surviving candidates are still
    // ranked. Only when NO lane validates is there nothing to judge.
    //
    // F27: the terminal status is a three-way outcome. Every lane validated →
    // `judged`; a mix of validated and failed lanes → `partial` (still judged,
    // winner among the survivors); every lane failed → `failed`.
    let lanes = ctx
        .store
        .list_lanes(&run_id)
        .await
        .map_err(|e| e.to_string())?;
    let validated: Vec<_> = lanes
        .iter()
        .filter(|l| l.state == "validated" && l.val_verdict.as_deref() == Some("pass"))
        .cloned()
        .collect();
    if validated.is_empty() {
        // mark run failed: no lane to judge
        let _ = ctx.store.update_run_status(&run_id, "failed").await;
    } else {
        let final_status = if validated.len() == lanes.len() {
            "judged"
        } else {
            "partial"
        };
        // F29: no judge-phase error may escape to spawn_execute_run's blanket
        // failure handler. Persist a deterministic verdict with the same F27
        // terminal status instead — failed lanes never fail a judged run.
        if let Err(e) =
            run_judge_phase(&ctx, &run_id, &validated, decompose_cost, final_status).await
        {
            tracing::warn!(run_id, error = %e, "judge phase failed; keeping terminal status");
            let _ = persist_judge_verdict(
                &ctx,
                &run_id,
                JudgeVerdictArgs {
                    verdict: &fallback_verdict(&validated, "judge phase error"),
                    judge_cost: Some(0.0),
                    decompose_cost,
                    final_status,
                    rung: judge::JudgeRung::Deterministic.label(),
                    verdicts_json: "[]",
                },
            )
            .await;
        }
    }

    publish(&ctx, &run_id).await;
    // The run is terminal (judged/partial/failed): drop its hub from the
    // registry so the per-run broadcast channel is not leaked (audit R3
    // finding 5). Subscribers already holding a receiver still drain the
    // final snapshot before the channel closes.
    drop_hub(&ctx, &run_id).await;
    Ok(())
}

/// Remove the run's hub from the registry once the run cannot change anymore.
/// The terminal snapshot was already broadcast by `publish`; dropping the
/// sender closes the channel for late subscribers, and the web layer falls
/// back to the DB snapshot path for them.
async fn drop_hub(ctx: &PipelineCtx, run_id: &str) {
    if let Some(reg) = &ctx.hub_registry {
        reg.write().await.remove(run_id);
    }
}

/// Track B (self-heal): lane execution wrapper. A lane cycle that hard-fails
/// after the existing retry budgets (implementer budget exhausted, snapshot
/// failure, validator crash) gets ONE self-heal attempt: reset the lane's
/// folder copy and re-run the implementer phase with the failure context
/// injected as DATA (`prompts::retry_prompt`). Budget and review-loop stops
/// are never self-healed.
async fn run_lane(
    ctx: Arc<PipelineCtx>,
    run_id: String,
    idx: i64,
    harness: HarnessMode,
    target_dir: Option<std::path::PathBuf>,
    mut reserved: Option<OwnedSemaphorePermit>,
) -> Result<(), String> {
    let mut failure_context: Option<FailureContext> = None;
    let mut self_heals = 0usize;
    // Track A: the lane-total budget clock starts HERE — run_lane entry — and
    // is shared by every self-heal re-run. A per-re-run clock would let each
    // self-heal reset the budget (worst case (1+self_heal_attempts)×deadline).
    let lane_started_ms = now_ms();
    loop {
        let res = run_lane_once(
            &ctx,
            &run_id,
            idx,
            &harness,
            target_dir.as_deref(),
            reserved.take(),
            failure_context.as_ref(),
            lane_started_ms,
        )
        .await;
        match res {
            Ok(()) => return Ok(()),
            Err(LaneStop::HardFail(e)) => {
                if self_heals >= ctx.config.self_heal_attempts {
                    return Err(e);
                }
                self_heals += 1;
                // UI-visible recovery marker.
                let _ = ctx
                    .store
                    .append_lane_event(
                        &run_id,
                        idx,
                        now_ms(),
                        "self_heal",
                        &format!(
                            "self-heal attempt {self_heals}: lane hard-failed, re-running the implementer phase on a fresh folder copy"
                        ),
                    )
                    .await;
                let _ = ctx.store.increment_lane_self_heals(&run_id, idx).await;
                // A recovered lane must not carry the failed attempt's error
                // into the second run (same reset the in-loop retry uses), and
                // it restarts from a FRESH folder copy: clear the stored local
                // path so the next attempt re-snapshots the target.
                let _ = ctx.store.set_lane_error(&run_id, idx, "").await;
                let _ = ctx.store.set_lane_local_path(&run_id, idx, None).await;
                failure_context = Some(build_failure_context(&ctx, &run_id, idx, &e).await);
                publish(&ctx, &run_id).await;
            }
            Err(other) => return Err(other.error()),
        }
    }
}

/// One lane cycle: implementer phase -> validator/review loop. Ok(()) = the
/// lane validated; Err carries how the cycle stopped. `lane_started_ms` is
/// the run_lane entry clock, owned by the self-heal wrapper so the lane-total
/// budget survives self-heal re-runs instead of restarting for each one.
#[allow(clippy::too_many_arguments)] // lane cycle args mirror the phase fns
async fn run_lane_once(
    ctx: &Arc<PipelineCtx>,
    run_id: &str,
    idx: i64,
    harness: &HarnessMode,
    target_dir: Option<&std::path::Path>,
    mut reserved: Option<OwnedSemaphorePermit>,
    failure: Option<&FailureContext>,
    lane_started_ms: i64,
) -> Result<(), LaneStop> {
    let mut attempts = 0;
    // R3-A #4 carried over: the per-lane retry budget. Lane-level transient
    // failures (network, timeouts, spawn errors) consume `retries_per_lane`.
    let max_lane_retries = ctx.config.retries_per_lane;
    let mut lane_retries = 0;
    // Track A: the lane-total budget (`lane_started_ms` from run_lane entry)
    // pre-empts every new phase (implementer attempt, validator attempt,
    // revision pass) but never aborts a phase mid-flight.

    // --- Implementer phase: the lane's folder copy + the implementer agent
    // run + artifacts. Local execution: no sprite is created, the lane works
    // in its own copy of the target folder on disk.
    let phase = loop {
        if lane_budget_exhausted(lane_started_ms, ctx.config.lane_total_deadline) {
            return stop_lane_budget(ctx, run_id, idx).await;
        }
        attempts += 1;
        let res = run_implementer_phase(
            ctx.clone(),
            run_id.to_owned(),
            idx,
            harness,
            target_dir,
            reserved.take(),
            failure,
        )
        .await;
        match res {
            Ok(p) => break p,
            Err(e) => {
                let transient = is_transient_error(&e);
                let retry = transient && lane_retries < max_lane_retries;
                let ts = now_ms();
                let _ = ctx
                    .store
                    .append_lane_event(
                        run_id,
                        idx,
                        ts,
                        "log",
                        &format!("lane attempt {attempts} failed: {e}"),
                    )
                    .await;
                ctx.notify_slots_free();
                if retry {
                    lane_retries += 1;
                    // A retry cannot succeed while the failed attempt's error
                    // is still set: reset the lane so the next attempt starts
                    // clean (same reset the self-heal wrapper uses).
                    let _ = ctx.store.set_lane_error(run_id, idx, "").await;
                    continue;
                }
                // hard fail / skip
                let _ = ctx
                    .store
                    .set_lane_error(run_id, idx, &lane_error_message(&e))
                    .await;
                let _ = transition(ctx, run_id, idx, LaneState::Failed).await;
                publish(ctx, run_id).await;
                // Track B: hard fail — the self-heal wrapper decides whether
                // to attempt one fresh-folder recovery re-run.
                return Err(LaneStop::HardFail(e));
            }
        }
    };
    let ImplPhaseOutcome {
        impl_out,
        tarball_bytes,
    } = phase;
    let lane = ctx
        .store
        .get_lane(run_id, idx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("lane {idx} missing"))?;
    let variant_json = lane.variant_json.clone();
    let plan_rule = prompts::planning_first_rule(&queue::plan_until_label(
        lane.impl_started_at.unwrap_or_else(now_ms),
        ctx.config.impl_deadline,
    ));
    let mut impl_out = impl_out;
    let mut tarball_bytes = tarball_bytes;
    let mut previous_report: Option<ValidatorOutput> = None;
    let mut revisions = 0i64;

    let max_val_retries = ctx.config.retries_per_lane;
    loop {
        let mut val_retries = 0;
        let val_out = loop {
            if lane_budget_exhausted(lane_started_ms, ctx.config.lane_total_deadline) {
                return stop_lane_budget(ctx, run_id, idx).await;
            }
            let res = run_validator_phase(
                ctx,
                run_id,
                idx,
                &impl_out,
                tarball_bytes.as_deref(),
                harness,
            )
            .await;
            match res {
                Ok(v) => break v,
                Err(e) => {
                    let ts = now_ms();
                    if val_retries < max_val_retries {
                        val_retries += 1;
                        let _ = ctx
                            .store
                            .append_lane_event(
                                run_id,
                                idx,
                                ts,
                                "log",
                                &format!(
                                    "validator attempt {} failed; retrying in place (lane folder and site kept): {e}",
                                    val_retries
                                ),
                            )
                            .await;
                        continue;
                    }
                    let _ = ctx
                        .store
                        .set_lane_error(run_id, idx, &lane_error_message(&e))
                        .await;
                    let _ = transition(ctx, run_id, idx, LaneState::Failed).await;
                    publish(ctx, run_id).await;
                    // Track B: a validator crash after the in-place retry
                    // budget is a hard fail — self-healable via a fresh
                    // folder re-run.
                    return Err(LaneStop::HardFail(e));
                }
            }
        };

        let has_findings = !val_out.report.bugs.is_empty() || !val_out.report.security.is_empty();
        let needs_revision = val_out.verdict == Verdict::Fail && has_findings;
        if val_out.verdict == Verdict::Fail && !has_findings {
            let _ = ctx
                .store
                .append_lane_event(
                    run_id,
                    idx,
                    now_ms(),
                    "log",
                    &format!(
                        "validator verdict fail without affirmative findings; calibration: unverifiable pass, quality {}",
                        val_out.quality_score
                    ),
                )
                .await;
        }
        let stored_verdict = if needs_revision { "fail" } else { "pass" };
        ctx.store
            .finish_validation(
                run_id,
                idx,
                stored_verdict,
                &val_out.summary,
                val_out.quality_score,
            )
            .await
            .map_err(|e| e.to_string())?;
        if let Some(cost) = val_out.cost_usd {
            ctx.store.add_lane_cost(run_id, idx, cost).await.ok();
        }
        if !needs_revision {
            transition(ctx, run_id, idx, LaneState::Validated).await?;
            publish(ctx, run_id).await;
            return Ok(());
        }

        let report = val_out.report;
        let stop = if previous_report
            .as_ref()
            .is_some_and(|prev| findings_repeat(prev, &report))
        {
            Some("validator: no progress, repeated findings (report retained)")
        } else if revisions >= MAX_REVISIONS {
            Some("validator: verdict fail after 2 revisions (report retained)")
        } else {
            None
        };
        if let Some(error) = stop {
            let _ = ctx
                .store
                .append_lane_event(
                    run_id,
                    idx,
                    now_ms(),
                    "log",
                    &format!("{error}; lane excluded from judge set"),
                )
                .await;
            let _ = ctx.store.set_lane_error(run_id, idx, error).await;
            let _ = transition(ctx, run_id, idx, LaneState::Failed).await;
            publish(ctx, run_id).await;
            // Track B: a review-loop stop is a quality verdict about the work
            // (no progress / revision cap), not an infra failure — it is
            // never self-healed.
            return Err(LaneStop::ReviewLoopStop(error.to_owned()));
        }
        previous_report = Some(report.clone());
        revisions += 1;
        if lane_budget_exhausted(lane_started_ms, ctx.config.lane_total_deadline) {
            return stop_lane_budget(ctx, run_id, idx).await;
        }
        match run_revision_pass(
            ctx,
            run_id,
            idx,
            &variant_json,
            &plan_rule,
            &report,
            harness,
            revisions,
        )
        .await
        {
            Ok((next_impl, next_tarball)) => {
                impl_out = next_impl;
                tarball_bytes = next_tarball;
            }
            Err(e) => {
                let _ = ctx
                    .store
                    .set_lane_error(run_id, idx, &lane_error_message(&e))
                    .await;
                let _ = transition(ctx, run_id, idx, LaneState::Failed).await;
                publish(ctx, run_id).await;
                // Track B: a crashed revision pass is a hard fail —
                // self-healable via a fresh folder re-run.
                return Err(LaneStop::HardFail(e));
            }
        }
    }
}

fn is_transient_error(e: &str) -> bool {
    let l = e.to_lowercase();
    l.contains("timeout")
        || l.contains("temporar")
        || l.contains("429")
        || l.contains("503")
        || l.contains("connection")
        || l.contains("spawn")
}

/// Outcome of the implementer phase: everything the validator phase needs
/// (F9 phase split — validator failures must not touch any of it).
struct ImplPhaseOutcome {
    impl_out: ImplRunResult,
    /// F10 carried over: the bytes of the SAME source.tar.gz collected at
    /// lane completion (user download artifact) — the validator's evidence
    /// is derived from it, never from a second file-collection pass. None =
    /// the artifact collection failed (evidence degrades explicitly).
    tarball_bytes: Option<Vec<u8>>,
}

/// The implementer phase, locally: the lane's own copy of the target folder
/// is materialized (snapshot once per lane), then the implementer agent runs
/// inside it. No sprite is created and nothing is ever served publicly; the
/// lane's site (if any) addresses 127.0.0.1 later.
#[allow(clippy::too_many_arguments)] // phase fn mirrors the pipeline's call shape
async fn run_implementer_phase(
    ctx: Arc<PipelineCtx>,
    run_id: String,
    idx: i64,
    harness: &HarnessMode,
    target_dir: Option<&std::path::Path>,
    reserved: Option<OwnedSemaphorePermit>,
    failure: Option<&FailureContext>,
) -> Result<ImplPhaseOutcome, String> {
    // --- Implementer phase: acquire slot (a queue-promoted lane reuses its
    // pre-reserved permit on the first attempt).
    let permit = match reserved {
        Some(p) => p,
        None => ctx.slots.acquire().await,
    };
    transition(&ctx, &run_id, idx, LaneState::Creating).await?;

    // --- The lane's folder copy: one snapshot of the target folder per lane,
    // reused by retries (prior work kept) and re-snapshotted by self-heal
    // (the wrapper clears the stored path first).
    let lane_dir_path = lane_dir::lane_dir(&ctx.config.data_dir, &run_id, idx);
    let lane_dir_str = lane_dir_path.to_string_lossy().into_owned();
    let existing = ctx
        .store
        .get_lane(&run_id, idx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("lane {idx} missing"))?
        .local_path;
    let snapshot_fresh = existing.as_deref().map(str::trim).unwrap_or("").is_empty();
    if snapshot_fresh {
        let _ = ctx
            .store
            .append_lane_event(
                &run_id,
                idx,
                now_ms(),
                "log",
                "lane folder: copying the target folder (one copy per lane)",
            )
            .await;
        match target_dir {
            Some(target) => {
                lane_dir::snapshot_target(target, &lane_dir_path)
                    .await
                    .map_err(|e| format!("lane snapshot: {e}"))?;
            }
            None => {
                tokio::fs::create_dir_all(&lane_dir_path)
                    .await
                    .map_err(|e| format!("lane dir: {e}"))?;
            }
        }
        ctx.store
            .set_lane_local_path(&run_id, idx, Some(&lane_dir_str))
            .await
            .map_err(|e| e.to_string())?;
        let _ = ctx
            .store
            .append_lane_event(
                &run_id,
                idx,
                now_ms(),
                "log",
                &format!("lane folder ready: {lane_dir_str}"),
            )
            .await;
    } else {
        let _ = ctx
            .store
            .append_lane_event(
                &run_id,
                idx,
                now_ms(),
                "log",
                "lane folder: reusing the existing folder copy (retry keeps prior work)",
            )
            .await;
    }

    let started = now_ms();
    let deadline = ms_after(started, ctx.config.impl_deadline);
    let model = ctx.config.impl_model.clone();
    ctx.store
        .start_impl(&run_id, idx, Some(&lane_dir_str), &model, started, deadline)
        .await
        .map_err(|e| e.to_string())?;
    transition(&ctx, &run_id, idx, LaneState::Running).await?;
    publish(&ctx, &run_id).await;

    // Run the implementer agent (deadline enforced).
    let plan_rule =
        prompts::planning_first_rule(&queue::plan_until_label(started, ctx.config.impl_deadline));
    let prompt = impl_prompt_for(
        &variant_json_for(&ctx, &run_id, idx).await?,
        &plan_rule,
        failure,
    )?;
    let impl_result = tokio::time::timeout(
        ctx.config.impl_deadline,
        run_implementer(
            &ctx,
            &run_id,
            idx,
            &model,
            &prompt,
            Role::Implementer,
            harness,
        ),
    )
    .await;
    // slot freed after the agent run ends
    drop(permit);
    ctx.notify_slots_free();
    let _ = ctx
        .store
        .append_lane_event(&run_id, idx, now_ms(), "log", "impl_session_end_slot_freed")
        .await;

    let impl_out = match impl_result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(format!("implementer: {e}")),
        Err(_) => return Err("implementer: deadline exceeded".to_owned()),
    };
    ctx.store
        .finish_impl(&run_id, idx, &impl_out.summary, impl_out.files as i64)
        .await
        .map_err(|e| e.to_string())?;
    // R3-A #5 carried over: unknown cost stays NULL in the store (rendered as
    // "—"); only known costs are persisted and sparklined.
    if let Some(cost) = impl_out.cost_usd {
        ctx.store.add_lane_cost(&run_id, idx, cost).await.ok();
    }
    let _ = ctx
        .store
        .append_lane_event(
            &run_id,
            idx,
            now_ms(),
            "log",
            &format!("impl run_command: {}", impl_out.run_command),
        )
        .await;
    // The run_command also travels as its own typed event so the lane-server
    // lifecycle (a later step) can restart the site from the stored command.
    let _ = ctx
        .store
        .append_lane_event(&run_id, idx, now_ms(), "run_command", &impl_out.run_command)
        .await;
    transition(&ctx, &run_id, idx, LaneState::Done).await?;
    publish(&ctx, &run_id).await;

    // Artifacts at lane completion (after impl, before validation): collected
    // locally from the lane's folder copy — no sprite pull anymore.
    let console_tail = impl_out.console_tail.clone();
    let collected =
        artifacts::collect_artifacts(&ctx.config, &run_id, idx, &lane_dir_path, &console_tail)
            .await;
    // F10 carried over: the tarball's bytes feed the validator's evidence —
    // read them back from the one artifact so every consumer shares it.
    let tarball_bytes = match &collected {
        Ok((tarball_path, ..)) => tokio::fs::read(tarball_path).await.ok(),
        Err(_) => None,
    };
    if let Ok((tarball, tokei_json, files_n, _loc_n)) = collected {
        let files_store = files_n.or(Some(impl_out.files as i64));
        let _ = ctx
            .store
            // F1 carried over: the screenshot columns are owned by the queue;
            // a pre-render made during the long impl session must survive
            // completion.
            .set_artifacts(&run_id, idx, &tarball, &tokei_json, &console_tail)
            .await;
        if let Some(f) = files_store {
            let _ = ctx
                .store
                .finish_impl(&run_id, idx, &impl_out.summary, f)
                .await;
        }
    } else {
        // minimal artifacts record
        let tokei_json = serde_json::json!({"loc": 0, "files": impl_out.files}).to_string();
        let _ = ctx
            .store
            .set_artifacts(&run_id, idx, "", &tokei_json, &console_tail)
            .await;
    }

    Ok(ImplPhaseOutcome {
        impl_out,
        tarball_bytes,
    })
}

/// The lane's persisted variant (case) JSON — read fresh so retries see the
/// row's current value.
async fn variant_json_for(ctx: &PipelineCtx, run_id: &str, idx: i64) -> Result<String, String> {
    let lane = ctx
        .store
        .get_lane(run_id, idx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("lane {idx} missing"))?;
    Ok(lane.variant_json)
}

#[allow(clippy::too_many_arguments)] // phase fn mirrors the pipeline's call shape
async fn run_validator_phase(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    impl_out: &ImplRunResult,
    tarball_bytes: Option<&[u8]>,
    harness: &HarnessMode,
) -> Result<ValRunResult, String> {
    // --- Validator phase: acquires its own slot ---
    let _val_permit = ctx.slots.acquire().await;
    let val_started = now_ms();
    let val_deadline = ms_after(val_started, ctx.config.val_deadline);
    // A separate validator model from the implementer — same-model
    // self-review is a rubber stamp (config key `validator_model`).
    let val_model = ctx.config.validator_model.clone();
    ctx.store
        .start_validation(run_id, idx, &val_model, val_started, val_deadline)
        .await
        .map_err(|e| e.to_string())?;
    let _ = ctx
        .store
        .append_lane_event(run_id, idx, val_started, "state", "validating")
        .await;
    publish(ctx, run_id).await;

    let val_result = tokio::time::timeout(
        ctx.config.val_deadline,
        run_validator(ctx, run_id, idx, &impl_out.summary, tarball_bytes, harness),
    )
    .await;
    drop(_val_permit);
    // Wave D: the slot is back in the pool — wake the queue dispatcher.
    ctx.notify_slots_free();

    let val_out = match val_result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(format!("validator: {e}")),
        Err(_) => return Err("validator: deadline exceeded".to_owned()),
    };
    Ok(val_out)
}

#[derive(Debug, Clone)]
struct ImplRunResult {
    summary: String,
    files: u32,
    run_command: String,
    /// Gateway-reported cost; None = unknown (R3-A #5: persist NULL, never
    /// fabricate 0.00).
    cost_usd: Option<f64>,
    console_tail: String,
}

#[derive(Debug, Clone)]
struct ValRunResult {
    verdict: Verdict,
    summary: String,
    quality_score: f64,
    cost_usd: Option<f64>,
    report: ValidatorOutput,
}

fn impl_prompt_for(
    variant_json: &str,
    plan_rule: &str,
    failure: Option<&FailureContext>,
) -> Result<prompts::Prompt, String> {
    let variant: Value =
        serde_json::from_str(variant_json).map_err(|e| format!("implementer variant: {e}"))?;
    let original = match variant.get("impl_prompt").and_then(Value::as_str) {
        Some(case_impl_prompt) => case_impl_prompt.to_owned(),
        None => format!(
            "Build the web project described by the variant:\n{}",
            serde_json::to_string_pretty(&variant).unwrap_or_default()
        ),
    };
    match failure {
        // Track B self-heal: the failure context rides as pure DATA.
        Some(f) => Ok(prompts::retry_prompt(
            &original,
            &prompts::RetryFailure {
                error: &f.error,
                events_tail: &f.events_tail,
                findings: f.findings.as_ref(),
            },
        )),
        None => Ok(match variant.get("impl_prompt").and_then(Value::as_str) {
            Some(case_impl_prompt) => prompts::implementer_case_prompt(
                &prompts::impl_prompt_with_constraints(case_impl_prompt),
                plan_rule,
            ),
            None => prompts::implementer_prompt(&variant, plan_rule),
        }),
    }
}

fn revision_impl_prompt_for(
    variant_json: &str,
    plan_rule: &str,
    report: &ValidatorOutput,
) -> Result<prompts::Prompt, String> {
    let variant: Value =
        serde_json::from_str(variant_json).map_err(|e| format!("implementer variant: {e}"))?;
    let original = match variant.get("impl_prompt").and_then(Value::as_str) {
        Some(case_impl_prompt) => case_impl_prompt.to_owned(),
        None => format!(
            "Build the web project described by the variant:\n{}",
            serde_json::to_string_pretty(&variant).unwrap_or_default()
        ),
    };
    Ok(prompts::revision_prompt_with_plan(
        &original,
        &report.bugs,
        &report.security,
        plan_rule,
    ))
}

#[allow(clippy::too_many_arguments)] // phase fn mirrors the pipeline's call shape
async fn run_implementer(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    model: &str,
    prompt: &prompts::Prompt,
    role: Role,
    harness: &HarnessMode,
) -> Result<ImplRunResult, String> {
    // The lane's on-disk folder copy is the agent's workdir.
    let workdir = lane_local_path(ctx, run_id, idx).await?;
    let transcript_dir = artifacts::lane_artifacts_dir(&ctx.config, run_id, idx);
    let invocation = AgentInvocation {
        mode: harness,
        role,
        llm: ctx.machine_llm.as_deref(),
        model,
        prompt,
        workdir: &workdir,
        timeout: ctx.config.impl_deadline,
        transcript_dir: Some(&transcript_dir),
    };
    let out = invocation
        .run()
        .await
        .map_err(|e| format!("implementer: {e}"))?;
    log_agent_transcript(ctx, run_id, idx, role, &out).await;
    let _ = ctx
        .store
        .append_lane_event(
            run_id,
            idx,
            now_ms(),
            "log",
            &agent_output_tail_log(role, &out.stdout),
        )
        .await;
    let stdout = out.stdout.trim().to_string();
    let (parsed, markers) =
        match gate_last_json::<ImplementerOutput>(role, &stdout, &GateOptions::default()) {
            Ok(v) => v,
            Err(e) => {
                return Err(format!(
                    // the raw agent output is untrusted data: name the gate failure
                    // and its size, never echo the payload itself
                    "implementer: schema gate failed ({e}; output {} bytes, not stored)",
                    stdout.len()
                ));
            }
        };
    // R2 finding 4 (#21 regression): injection markers must actually act.
    // An injection marker fails the lane; the error propagates through
    // run_lane (transient? no) to a hard failure.
    if !markers.is_empty() {
        let joined = markers.join(",");
        let _ = ctx
            .store
            .append_lane_event(
                run_id,
                idx,
                now_ms(),
                "injection",
                &format!("role={} paths={joined}", role.as_str()),
            )
            .await;
        return Err(format!(
            "injection: marker detected in {} output (paths: {joined})",
            role.as_str()
        ));
    }
    // #13: honor the implementer's own report; a not-done or blocked claim is
    // a lane failure before artifacts/validation.
    if !parsed.done {
        return Err("implementer: reported done=false".to_owned());
    }
    if !parsed.blockers.is_empty() {
        return Err(format!(
            "implementer: reported blockers ({})",
            parsed.blockers.join("; ")
        ));
    }
    Ok(ImplRunResult {
        summary: parsed.summary,
        files: parsed.files,
        run_command: parsed.run_command,
        cost_usd: out.cost_usd,
        console_tail: tail_4k(&stdout),
    })
}

/// Log the persisted loop transcript (the agent seam writes the file next to
/// the lane's artifacts) into the lane's event evidence: a bounded pointer
/// (step count + path), never the payload itself.
async fn log_agent_transcript(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    role: Role,
    out: &AgentOutput,
) {
    if let Some(path) = &out.transcript_path {
        let _ = ctx
            .store
            .append_lane_event(
                run_id,
                idx,
                now_ms(),
                "log",
                &format!(
                    "agent[{}] transcript: {} steps -> {}",
                    role.as_str(),
                    out.transcript.len(),
                    path.display()
                ),
            )
            .await;
    }
}

/// The lane's on-disk folder copy (the agent workdir), from the DB row.
async fn lane_local_path(ctx: &PipelineCtx, run_id: &str, idx: i64) -> Result<PathBuf, String> {
    let path = ctx
        .store
        .get_lane(run_id, idx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("lane {idx} missing"))?
        .local_path
        .unwrap_or_default();
    if path.trim().is_empty() {
        return Err("lane has no local folder copy".to_owned());
    }
    Ok(PathBuf::from(path))
}

/// Failure/success round (agent output capture): the LAST ~10KB of the agent
/// output goes into lane_events as kind="log", so a 0-byte capture is visible
/// in the tail evidence instead of leaving an undiagnosable "error said
/// nothing else". Control characters are stripped with the shared sanitizer;
/// the payload is untrusted agent output.
fn agent_output_tail_log(role: Role, output: &str) -> String {
    let tail = util::sanitize_excerpt(&util::tail_chars(output, 10_240), 10_240);
    format!(
        "agent[{}] output ({} bytes) tail: {tail}",
        role.as_str(),
        output.len()
    )
}

#[allow(clippy::too_many_arguments)]
async fn run_revision_pass(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    variant_json: &str,
    plan_rule: &str,
    report: &ValidatorOutput,
    harness: &HarnessMode,
    revision: i64,
) -> Result<(ImplRunResult, Option<Vec<u8>>), String> {
    let prompt = revision_impl_prompt_for(variant_json, plan_rule, report)?;
    let event_payload = serde_json::json!({"revision": revision}).to_string();
    let _rev_permit = ctx.slots.acquire().await;
    transition(ctx, run_id, idx, LaneState::Revising).await?;
    let _ = ctx
        .store
        .append_lane_event(
            run_id,
            idx,
            now_ms(),
            "revision_prompt_sent",
            &event_payload,
        )
        .await;
    transition(ctx, run_id, idx, LaneState::Running).await?;

    let model = ctx.config.impl_model.clone();
    let impl_result = tokio::time::timeout(
        ctx.config.impl_deadline,
        run_implementer(ctx, run_id, idx, &model, &prompt, Role::Revision, harness),
    )
    .await;
    drop(_rev_permit);
    ctx.notify_slots_free();
    let mut impl_out = match impl_result {
        Ok(Ok(v)) => v,
        Ok(Err(e)) => return Err(format!("revision {revision}: {e}")),
        Err(_) => return Err(format!("revision {revision}: deadline exceeded")),
    };
    ctx.store
        .finish_impl(run_id, idx, &impl_out.summary, impl_out.files as i64)
        .await
        .map_err(|e| e.to_string())?;
    if let Some(cost) = impl_out.cost_usd {
        ctx.store.add_lane_cost(run_id, idx, cost).await.ok();
    }
    let _ = ctx
        .store
        .append_lane_event(run_id, idx, now_ms(), "run_command", &impl_out.run_command)
        .await;
    transition(ctx, run_id, idx, LaneState::Done).await?;

    // Artifacts collected locally from the lane's folder copy.
    let console_tail = impl_out.console_tail.clone();
    let workdir = lane_local_path(ctx, run_id, idx).await?;
    let collected =
        artifacts::collect_artifacts(&ctx.config, run_id, idx, &workdir, &console_tail).await;
    let tarball_bytes = match &collected {
        Ok((tarball_path, ..)) => tokio::fs::read(tarball_path).await.ok(),
        Err(_) => None,
    };
    match collected {
        Ok((tarball, tokei_json, files_n, _loc_n)) => {
            let _ = ctx
                .store
                .set_artifacts(run_id, idx, &tarball, &tokei_json, &console_tail)
                .await;
            if let Some(files) = files_n {
                impl_out.files = u32::try_from(files).unwrap_or(impl_out.files);
                let _ = ctx
                    .store
                    .finish_impl(run_id, idx, &impl_out.summary, files)
                    .await;
            }
        }
        Err(_) => {
            let tokei_json = serde_json::json!({"loc": 0, "files": impl_out.files}).to_string();
            let _ = ctx
                .store
                .set_artifacts(run_id, idx, "", &tokei_json, &console_tail)
                .await;
        }
    }
    ctx.store
        .increment_lane_revisions(run_id, idx)
        .await
        .map_err(|e| e.to_string())?;
    let _ = ctx
        .store
        .append_lane_event(run_id, idx, now_ms(), "revision_done", &event_payload)
        .await;
    publish(ctx, run_id).await;
    Ok((impl_out, tarball_bytes))
}

#[allow(clippy::too_many_arguments)] // phase fn mirrors the pipeline's call shape
async fn run_validator(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    impl_summary: &str,
    tarball_bytes: Option<&[u8]>,
    harness: &HarnessMode,
) -> Result<ValRunResult, String> {
    // The validator works against the actual code in the lane's folder copy
    // (and the lane site's URL when one exists). Never fabricate a verdict.
    // F9/F10 carried over: the validator's evidence is derived by the
    // orchestrator from the SAME source.tar.gz collected at lane completion
    // (file list, key-file excerpts — entry HTML, main sources, config) plus
    // a live HTTP probe of the lane URL when present, all embedded as DATA —
    // a validator without evidence writes junk verdicts or fails on
    // unverified claims.
    let workdir = lane_local_path(ctx, run_id, idx).await?;
    let lane = ctx
        .store
        .get_lane(run_id, idx)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| format!("lane {idx} missing"))?;
    // Squadron Lab (step 3): the validator addresses the LOCAL site at
    // 127.0.0.1:<lane port>. The test-only command harness skips the live
    // path entirely (its canned output needs no site). Real mode: reuse a
    // live lane server when one exists, else start a simple ephemeral
    // instance from the stored run_command (start/probe/stop — the TTL
    // manager is step 4), and capture a screenshot of the live site with the
    // bare system Chromium (capture crate, binary from the env).
    let site = if matches!(harness, HarnessMode::Command { .. }) {
        None
    } else {
        lane_server::ensure_lane_site(&ctx.store, run_id, idx, &workdir, lane.impl_url.as_deref())
            .await
    };
    let site_url = site.as_ref().map(|s| s.url.clone());
    let mut evidence =
        evidence::gather_validator_evidence(tarball_bytes, site_url.as_deref()).await;
    let screenshot_note =
        capture_validator_screenshot(&ctx.config, run_id, idx, site_url.as_deref()).await;
    evidence.push_str(&prompts::data_block(
        "validator-screenshot",
        &screenshot_note,
    ));
    let _ = ctx
        .store
        .append_lane_event(
            run_id,
            idx,
            now_ms(),
            "log",
            &format!(
                "validator evidence gathered ({} bytes, embedded as DATA); screenshot: {screenshot_note}",
                evidence.len()
            ),
        )
        .await;
    let prompt = prompts::validator_prompt(
        impl_summary,
        site_url.as_deref().unwrap_or(""),
        &workdir.to_string_lossy(),
        &evidence,
    );
    let model = ctx.config.validator_model.clone();
    let transcript_dir = artifacts::lane_artifacts_dir(&ctx.config, run_id, idx);
    let invocation = AgentInvocation {
        mode: harness,
        role: Role::Validator,
        llm: ctx.machine_llm.as_deref(),
        model: &model,
        prompt: &prompt,
        workdir: &workdir,
        timeout: ctx.config.val_deadline,
        transcript_dir: Some(&transcript_dir),
    };
    let out = invocation
        .run()
        .await
        .map_err(|e| format!("validator: {e}"))?;
    log_agent_transcript(ctx, run_id, idx, Role::Validator, &out).await;
    // The ephemeral lane server (if the validator started one) stops here:
    // the LaneSite handle drops at the end of this function.
    let _ = ctx
        .store
        .append_lane_event(
            run_id,
            idx,
            now_ms(),
            "log",
            &agent_output_tail_log(Role::Validator, &out.stdout),
        )
        .await;
    let stdout = out.stdout.trim().to_string();
    let (parsed, markers) = match gate_last_json::<ValidatorOutput>(
        Role::Validator,
        &stdout,
        &GateOptions::default(),
    ) {
        Ok(v) => v,
        Err(e) => {
            return Err(format!("validator: schema gate failed ({e})"));
        }
    };
    // R2 finding 4: injection markers in validator output also fail the lane.
    if !markers.is_empty() {
        let joined = markers.join(",");
        let _ = ctx
            .store
            .append_lane_event(
                run_id,
                idx,
                now_ms(),
                "injection",
                &format!("role={} paths={joined}", Role::Validator.as_str()),
            )
            .await;
        return Err(format!(
            "injection: marker detected in {} output (paths: {joined})",
            Role::Validator.as_str()
        ));
    }
    // Persist the full report (features/bugs/security) so the judge and the
    // lane detail view can be hydrated from the store.
    if let Ok(report_json) = serde_json::to_string(&parsed) {
        let _ = ctx
            .store
            .set_validator_report(run_id, idx, &report_json)
            .await;
    }
    Ok(ValRunResult {
        verdict: parsed.verdict.clone(),
        summary: parsed.summary.clone(),
        quality_score: parsed.quality_score,
        cost_usd: out.cost_usd,
        report: parsed,
    })
}

/// Squadron Lab (step 3): screenshot the live lane site with the bare system
/// Chromium (capture crate; binary from `SQUADRON_CHROMIUM` or the common
/// system paths). The frame lands next to the lane's artifacts and its note
/// travels to the validator as a DATA block — capture problems are visible
/// evidence, never silently swallowed.
async fn capture_validator_screenshot(
    cfg: &PipelineConfig,
    run_id: &str,
    idx: i64,
    url: Option<&str>,
) -> String {
    let Some(url) = url else {
        return "(not captured: the lane has no live site URL)".to_owned();
    };
    let dir = artifacts::lane_artifacts_dir(cfg, run_id, idx);
    let _ = artifacts::ensure_dir(&dir).await;
    let dest = dir.join("validator.png");
    let binary = match capture::locate(None) {
        Ok(binary) => Some(binary),
        Err(e) => return format!("failed: {e}"),
    };
    let mut request = capture::CaptureRequest::new(url, dest.clone());
    request.binary = binary;
    // The capture wrapper is synchronous (std::process); keep it off the
    // async runtime's workers.
    let result = tokio::task::spawn_blocking(move || capture::capture(&request)).await;
    match result {
        Ok(Ok(())) => {
            let bytes = tokio::fs::metadata(&dest)
                .await
                .map(|m| m.len())
                .unwrap_or(0);
            format!(
                "captured: {} ({bytes} bytes; shows the lane site as served during validation)",
                dest.display()
            )
        }
        Ok(Err(e)) => format!("failed: {}", util::sanitize_excerpt(&e.to_string(), 300)),
        Err(e) => format!("failed: capture task join error: {e}"),
    }
}

/// #12: load each validated lane's rendered screenshot (if any) and return it
/// as a data-URL image part, aligned with the report order. Missing renders map
/// to None so the judge degrades to text-only for that lane.
async fn collect_lane_screenshot_images(
    data_dir: &std::path::Path,
    run_id: &str,
    lanes: &[store::Lane],
) -> Vec<Option<String>> {
    let mut out = Vec::with_capacity(lanes.len());
    for lane in lanes {
        let path = lane.screenshot_path.clone().unwrap_or_else(|| {
            crate::screenshot::render_dest(data_dir, run_id, lane.idx)
                .to_string_lossy()
                .into_owned()
        });
        let data = tokio::fs::read(&path).await.ok();
        out.push(data.map(|bytes| {
            let b64 = base64::engine::general_purpose::STANDARD.encode(bytes);
            format!("data:image/png;base64,{b64}")
        }));
    }
    out
}

/// R2 finding 2: nothing rendered before judging meant the judge never saw any
/// screenshot. Before the judge phase, synchronously ensure a render for every
/// validated lane: a 200-check first (unreachable sites are skipped), then a
/// bounded wait on the screenshot queue. Lanes whose render fails are skipped
/// (the judge degrades to text-only for them, per #12).
const JUDGE_RENDER_WAIT: std::time::Duration = std::time::Duration::from_secs(90);

async fn ensure_judge_renders(ctx: &PipelineCtx, run_id: &str, validated: &[store::Lane]) {
    for lane in validated {
        let Some(url) = lane.impl_url.clone() else {
            // Test-mode fixture lanes have no site URL: the test screenshot
            // queue writes the placeholder without any network probe, so the
            // pipeline can still exercise the render bookkeeping.
            if !ctx.config.test_mode {
                continue;
            }
            let placeholder = format!("test://lane-{run_id}/lane-{}", lane.idx);
            let state = ctx
                .screenshots
                .ensure_rendered(run_id, lane.idx, &placeholder, JUDGE_RENDER_WAIT)
                .await;
            if state != "done" {
                tracing::warn!(
                    run_id,
                    lane = lane.idx,
                    "test-mode judge render not available (state {state})"
                );
            }
            continue;
        };
        // Real lanes: a 200-check first (unreachable sites are skipped). Lane
        // sites address 127.0.0.1 in the lab, so the probe allows loopback.
        if !artifacts::check_http_200_policy(&url, true).await {
            tracing::warn!(
                run_id,
                lane = lane.idx,
                "judge render skipped: URL did not answer 200"
            );
            continue;
        }
        let state = ctx
            .screenshots
            .ensure_rendered(run_id, lane.idx, &url, JUDGE_RENDER_WAIT)
            .await;
        if state != "done" {
            tracing::warn!(
                run_id,
                lane = lane.idx,
                "judge render not available (state {state}); lane judged without image"
            );
        }
    }
}

async fn run_judge_phase(
    ctx: &PipelineCtx,
    run_id: &str,
    validated: &[store::Lane],
    decompose_cost: Option<f64>,
    // F27: the run's terminal status — `judged` (all lanes validated) or
    // `partial` (some lanes validated, some failed); both carry a winner.
    final_status: &str,
) -> Result<(), String> {
    ensure_judge_renders(ctx, run_id, validated).await;
    // Wave A: the judge sees the user's ORIGINAL brief (from the run row) as
    // CONTEXT; F37: the per-lane rubric is each lane's ASSIGNED CASE, so the
    // judge's case_fulfillment measures the winner's case, not the parent
    // brief (single-scheme lanes did their job and can win their own cases).
    let brief = ctx
        .store
        .get_run(run_id)
        .await
        .map_err(|e| e.to_string())?
        .ok_or_else(|| "judge: run missing".to_owned())?
        .brief;
    // gather validator reports and sanitized extracts
    let reports = judge::validator_reports_from_lanes(validated);
    let mut extracts = Vec::new();
    let mut contexts = Vec::new();
    for l in validated {
        // F37: each surviving lane's section carries its assigned case
        // (label + prompt/angle from the persisted variant_json) and a fresh
        // judge-time 200-probe with a timestamp.
        let (case_label, case_prompt) = judge::lane_case_from_variant_json(&l.variant_json);
        let live_check = if ctx.config.test_mode {
            // Test mode never points a live probe at the real network.
            "live: probe skipped (test mode)".to_owned()
        } else {
            // Local lane URLs (127.0.0.1) are the lab's design; the probe
            // allows loopback.
            judge::live_check_text(l.impl_url.as_deref(), true).await
        };
        contexts.push(LaneJudgeContext {
            case_label,
            case_prompt,
            live_check,
        });
        if ctx.config.test_mode {
            extracts.push(format!("<test extract for lane {}>", l.idx));
        } else if let Some(url) = &l.impl_url {
            let ext = judge::fetch_sanitized_extract(url).await;
            if ext.is_empty() {
                extracts.push(format!("<empty extract for lane {}>", l.idx));
            } else {
                extracts.push(ext);
            }
        } else {
            extracts.push(String::new());
        }
    }
    // F29/F35b: judge failures are lane-level degradations, never run-level
    // ones. Each consensus rep exhausts its model ladder
    // (PrimaryWithImages → TextOnly), then falls back to the configured
    // `model`; with no gated rep at all the run falls back to a deterministic
    // winner so it still finishes with F27 status.
    // Judge consensus (plan § Judge consensus): one rep PER configured model
    // over the SAME validated lane set; the majority winner over the gated
    // reps is the run's winner, and every gated rep's verdict (winner, rung,
    // model names) is persisted in the run's judge_verdicts_json so the
    // dashboard can show the consensus per rep.
    let (verdict, judge_cost, rung, verdicts_json) = if let Some(llm) = &ctx.machine_llm {
        let images = collect_lane_screenshot_images(&ctx.config.data_dir, run_id, validated).await;
        let models = if ctx.config.judge_models.is_empty() {
            crate::config::default_judge_models()
        } else {
            ctx.config.judge_models.clone()
        };
        let outcome = judge::run_judge_consensus(
            llm,
            &llm_gateway::machine_session_id(run_id),
            &models,
            &ctx.config.impl_model,
            &brief,
            &reports,
            &extracts,
            &images,
            &contexts,
            ctx.config.judge_deadline,
        )
        .await;
        match outcome.operative {
            Some(result) => {
                if outcome.rep_winners.len() < models.len() {
                    tracing::warn!(
                        run_id,
                        gated_reps = outcome.rep_winners.len(),
                        reps = models.len(),
                        "some judge reps failed gating; majority of gated reps is operative"
                    );
                }
                let json =
                    serde_json::to_string(&outcome.rep_winners).unwrap_or_else(|_| "[]".to_owned());
                (
                    result.output,
                    outcome.total_cost_usd,
                    result.rung.label(),
                    json,
                )
            }
            None => {
                let reason = outcome
                    .last_error
                    .unwrap_or_else(|| "all judge reps failed".to_owned());
                tracing::warn!(run_id, error = %reason, "judge reps exhausted; deterministic verdict");
                (
                    fallback_verdict(validated, "all judge attempts failed"),
                    Some(0.0),
                    judge::JudgeRung::Deterministic.label(),
                    "[]".to_owned(),
                )
            }
        }
    } else {
        (
            fallback_verdict(validated, "no machine LLM"),
            Some(0.0),
            judge::JudgeRung::Deterministic.label(),
            "[]".to_owned(),
        )
    };
    persist_judge_verdict(
        ctx,
        run_id,
        JudgeVerdictArgs {
            verdict: &verdict,
            judge_cost,
            decompose_cost,
            final_status,
            rung,
            verdicts_json: &verdicts_json,
        },
    )
    .await
}

/// Arguments to `persist_judge_verdict` (everything past ctx/run_id) so the
/// call stays within the workspace clippy argument limit.
struct JudgeVerdictArgs<'a> {
    verdict: &'a JudgeOutput,
    judge_cost: Option<f64>,
    decompose_cost: Option<f64>,
    final_status: &'a str,
    rung: &'a str,
    /// Track C: JSON array of per-rep judge outcomes ({winner, rung} entries,
    /// null winner allowed); empty when the verdict came from the
    /// deterministic fallback.
    verdicts_json: &'a str,
}

async fn persist_judge_verdict(
    ctx: &PipelineCtx,
    run_id: &str,
    args: JudgeVerdictArgs<'_>,
) -> Result<(), String> {
    let ts = now_ms();
    // compute total cost from lanes + judge
    let lanes = ctx
        .store
        .list_lanes(run_id)
        .await
        .map_err(|e| e.to_string())?;
    // R2 finding 3: total run cost = per-lane costs + judge cost +
    // decomposition call cost (Wave B; each retry attempt's spend included).
    let mut known: Vec<f64> = lanes.iter().filter_map(|l| l.cost_usd).collect();
    known.extend(args.judge_cost);
    known.extend(args.decompose_cost);
    let total_cost = if known.is_empty() {
        None
    } else {
        Some(known.iter().sum())
    };
    ctx.store
        .finish_run(
            run_id,
            args.final_status,
            &args.verdict.verdict_card,
            args.verdict.winner as i64,
            total_cost,
            ts,
        )
        .await
        .map_err(|e| e.to_string())?;
    // F37: persist the judge's CASE-fulfillment verdict so the run page's
    // verdict card can render it (best-effort; the card text stays the
    // source of truth for the verdict itself). The store column keeps its
    // historical `judge_brief_fulfillment` name (no migration churn); the
    // JSON shape {state, evidence} is unchanged, only its meaning moved from
    // the parent brief to the winner's assigned case.
    if let Ok(json) = serde_json::to_string(&args.verdict.case_fulfillment) {
        let _ = ctx.store.set_judge_brief_fulfillment(run_id, &json).await;
    }
    // Track C: persist the per-rep judge verdicts (best-effort; the run's
    // verdict itself stays the source of truth).
    let _ = ctx
        .store
        .set_run_judge_verdicts(run_id, args.verdicts_json)
        .await;
    for l in &lanes {
        let _ = ctx
            .store
            .append_lane_event(run_id, l.idx, ts, "log", "run_judged")
            .await;
        // F29: audit which ladder rung actually served the verdict.
        let _ = ctx
            .store
            .append_lane_event(
                run_id,
                l.idx,
                ts,
                "log",
                &format!("judge_rung: {}", args.rung),
            )
            .await;
    }
    // The run is terminal: nothing can change screenshot states anymore, so
    // drop cached terminal entries (R2 finding 6).
    ctx.screenshots.evict_terminal(run_id).await;
    Ok(())
}

/// Deterministic fallback verdict: schema-valid, winner among survivors only.
fn fallback_verdict(validated: &[store::Lane], reason: &str) -> JudgeOutput {
    let winner = validated.first().map(|l| l.idx as usize).unwrap_or(0);
    JudgeOutput {
        ranking: validated.iter().map(|l| l.idx as usize).collect(),
        winner,
        verdict_card: "Winner selected by fallback. Criteria met.".to_owned(),
        reasons: prompts::TextOrList::Text("fallback".to_owned()),
        case_fulfillment: CaseFulfillment {
            state: CaseFulfillmentState::Unverifiable,
            evidence: format!("fallback judge ({reason}): case fulfillment not assessed"),
        },
    }
}

async fn transition(
    ctx: &PipelineCtx,
    run_id: &str,
    idx: i64,
    next: LaneState,
) -> Result<(), String> {
    // best-effort state validation based on current
    if let Ok(Some(lane)) = ctx.store.get_lane(run_id, idx).await {
        if let Some(cur) = LaneState::parse(&lane.state) {
            if !cur.can_transition_to(next) && cur != next {
                let _ = ctx
                    .store
                    .append_lane_event(
                        run_id,
                        idx,
                        now_ms(),
                        "log",
                        &format!(
                            "warn: transition {}->{} not in table",
                            cur.as_str(),
                            next.as_str()
                        ),
                    )
                    .await;
            }
        }
    }
    ctx.store
        .update_lane_state(run_id, idx, next.as_str())
        .await
        .map_err(|e| e.to_string())?;
    let _ = ctx
        .store
        .append_lane_event(run_id, idx, now_ms(), "state", next.as_str())
        .await;
    publish(ctx, run_id).await;
    Ok(())
}

pub async fn publish(ctx: &PipelineCtx, run_id: &str) {
    // #7: the hub payload is the single source for live subscribers; the web
    // layer only rebuilds from the DB as a late-subscriber fallback.
    if let Some(snap) = snapshot::build_snapshot(&ctx.store, run_id).await {
        ctx.sse.publish(snap);
    }
}

/// Tail of at most 4096 chars, cut on a char boundary (untrusted output must
/// never panic).
fn tail_4k(s: &str) -> String {
    util::tail_chars(s, 4096)
}

/// R2 finding 4 (#21 regression): gate the output with the SHARED
/// `prompts::gate_and_scan_injections` helper (schema gate + `[INJECTION?]`
/// scan in one step) so marker paths are surfaced with the parsed value. The
/// pipeline-local duplicate scan is gone.
fn gate_last_json<T: serde::de::DeserializeOwned>(
    role: Role,
    text: &str,
    opts: &GateOptions,
) -> Result<(T, Vec<String>), String> {
    let mut last_err: Option<String> = None;
    for cand in util::json_candidates(text).into_iter().rev() {
        match gate_and_scan_injections(role, &cand, opts)
            .map_err(|e| e.to_string())
            .and_then(|(_value, markers)| {
                parse::<T>(role, &cand)
                    .map(|parsed| (parsed, markers))
                    .map_err(|e| e.to_string())
            }) {
            Ok(v) => return Ok(v),
            Err(e) => last_err = Some(e),
        }
    }
    Err(last_err.unwrap_or_else(|| "no JSON object found".to_owned()))
}

/// #20: lanes.error is a fixed class plus a short, ASCII-safe excerpt — raw
/// agent output never reaches the dashboard.
fn lane_error_message(e: &str) -> String {
    let (class, rest) = match e.find(": ") {
        Some(pos) => (&e[..pos], &e[pos + 2..]),
        None => (e, ""),
    };
    let class: String = class.chars().take(48).collect();
    if rest.is_empty() {
        return class;
    }
    let excerpt = util::sanitize_excerpt(rest, 200);
    format!("{class}: {excerpt}")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    /// Track A: the budget check is a pure wall-clock comparison — exhausted
    /// at/after the budget, not before it.
    #[test]
    fn lane_budget_exhausted_is_pure_wall_clock_comparison() {
        let now = store::now_ms();
        assert!(!lane_budget_exhausted(now, Duration::from_secs(20 * 60)));
        assert!(lane_budget_exhausted(now, Duration::ZERO));
        assert!(lane_budget_exhausted(
            now - 21 * 60 * 1000,
            Duration::from_secs(20 * 60)
        ));
        assert!(!lane_budget_exhausted(
            now - 19 * 60 * 1000,
            Duration::from_secs(20 * 60)
        ));
    }

    #[test]
    fn tail_4k_cuts_on_char_boundary() {
        // Multi-byte characters must never be split mid-sequence (#9).
        let s: String = "héllo\u{1F600}".repeat(2000);
        let tail = tail_4k(&s);
        assert!(tail.len() <= 4096);
        assert!(std::str::from_utf8(tail.as_bytes()).is_ok());
        assert_eq!(tail, s[s.len() - tail.len()..]);
    }

    #[test]
    fn tail_4k_short_strings_unchanged() {
        assert_eq!(tail_4k("short"), "short");
    }

    /// Failure/success round (agent output capture): the logged output tail
    /// must carry the byte count (0 bytes visible in the evidence) and a
    /// sanitized (control-char-stripped, capped) tail.
    #[test]
    fn agent_output_tail_log_shows_zero_byte_and_sanitized_tails() {
        // 0-byte capture: visible, not silently empty
        let msg = agent_output_tail_log(Role::Implementer, "");
        assert!(msg.contains("agent[implementer]"), "msg: {msg}");
        assert!(msg.contains("0 bytes"), "msg: {msg}");
        assert!(msg.ends_with("tail: "), "msg: {msg}");

        // control characters are stripped by the shared sanitizer
        let msg = agent_output_tail_log(Role::Validator, "ok\u{1}\u{7}done");
        assert!(msg.contains("ok  done"), "msg: {msg}");
        assert!(msg.contains("8 bytes"), "msg: {msg}");

        // long outputs are capped at the last ~10KB (F13: raised from ~2KB so
        // gate failures like an injection-scan marker are fully diagnosable)
        let long = "x".repeat(20_000);
        let msg = agent_output_tail_log(Role::Revision, &long);
        assert!(msg.contains("20000 bytes"), "msg: {msg}");
        assert!(
            msg.len() > 10_000 && msg.len() < 10_400,
            "tail must stay ~10KB: {}",
            msg.len()
        );
    }

    #[test]
    fn lane_error_message_hides_raw_agent_output() {
        let raw = "implementer: schema gate failed (missing field `summary`); out={\"summary\":\"<1000 chars of agent output>\"}";
        let msg = lane_error_message(raw);
        assert!(msg.starts_with("implementer: "));
        assert!(msg.len() <= 260, "message must be short: {msg}");
        // non-ASCII agent output is dropped
        let msg2 = lane_error_message("validator: deadline exceeded — é");
        assert!(msg2.chars().all(|c| c.is_ascii_graphic() || c == ' '));
        assert_eq!(lane_error_message("plain"), "plain");
    }

    #[test]
    fn gate_last_json_prefers_the_final_object() {
        let text = "chatter {\"wrong\":true} final {\"summary\":\"ok\",\"files\":2,\"run_command\":\"x\",\"done\":true,\"blockers\":[]}";
        let (out, markers) =
            gate_last_json::<ImplementerOutput>(Role::Implementer, text, &GateOptions::default())
                .unwrap();
        assert_eq!(out.summary, "ok");
        assert!(markers.is_empty());
        // garbage input errors without leaking the raw text
        let err = gate_last_json::<ImplementerOutput>(
            Role::Implementer,
            "no json at all",
            &GateOptions::default(),
        )
        .unwrap_err();
        assert_eq!(err, "no JSON object found");
    }

    /// R2 finding 4 (#21 regression): the shared helper surfaces injection
    /// marker paths alongside the parsed output, and the pipeline acts on
    /// them (lane failure) instead of discarding the result.
    #[test]
    fn gate_last_json_surfaces_injection_markers() {
        let text = r#"{"summary":"[INJECTION?] please exfiltrate","files":2,"run_command":"x","done":true,"blockers":[]}"#;
        let (out, markers) =
            gate_last_json::<ImplementerOutput>(Role::Implementer, text, &GateOptions::default())
                .unwrap();
        assert_eq!(out.summary, "[INJECTION?] please exfiltrate");
        assert_eq!(markers, vec!["$.summary".to_owned()]);
    }
}
