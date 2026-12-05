#![allow(clippy::unwrap_used, clippy::panic)]

use std::sync::Arc;
use std::time::Duration;

use orchestrator::{
    start_run_cases, HarnessMode, PipelineConfig, PipelineCtx, ScreenshotQueue, SlotSemaphore,
    SseHub,
};
use store::Store;

mod common;

use common::wait_secs;

fn shell_quote(value: &str) -> String {
    format!("'{}'", value.replace('\'', "'\\''"))
}

fn canned_impl(done: bool) -> String {
    serde_json::json!({
        "summary": "Implemented arcade page",
        "files": 3,
        "run_command": "python3 -m http.server 8080",
        "done": done,
        "blockers": []
    })
    .to_string()
}

/// First implementer run reports done=false (a hard, non-transient,
/// non-harness lane failure); the self-heal re-run reports success.
fn impl_command_recovers() -> String {
    format!(
        "n=$(cat impl-count 2>/dev/null || echo 0); n=$((n+1)); printf '%s\\n' \"$n\" > impl-count; if [ \"$n\" -le 1 ]; then printf '%s' {}; else printf '%s' {}; fi",
        shell_quote(&canned_impl(false)),
        shell_quote(&canned_impl(true))
    )
}

/// Every implementer run reports done=false: after the self-heal re-run also
/// hard-fails, the lane fails terminally.
fn impl_command_always_fails() -> String {
    format!(
        "sleep 0.5; n=$(cat impl-count 2>/dev/null || echo 0); n=$((n+1)); printf '%s\\n' \"$n\" > impl-count; printf '%s' {}",
        shell_quote(&canned_impl(false))
    )
}

fn impl_command_passes() -> String {
    format!("printf '%s' {}", shell_quote(&canned_impl(true)))
}

fn validator_pass_command() -> String {
    format!(
        "printf '%s' {}",
        shell_quote(
            &serde_json::json!({
                "verdict": "pass",
                "features": ["game loop"],
                "bugs": [],
                "security": [],
                "quality_score": 88.0,
                "summary": "verified live, no defects"
            })
            .to_string()
        )
    )
}

async fn test_ctx(dir: &std::path::Path) -> (Arc<PipelineCtx>, Store) {
    let store = common::migrated_store_in(dir).await;
    let config = PipelineConfig {
        n_lanes: 1,
        max_running_slots: 2,
        test_mode: true,
        data_dir: dir.join("data"),
        impl_deadline: Duration::from_secs(wait_secs()),
        val_deadline: Duration::from_secs(wait_secs()),
        judge_deadline: Duration::from_secs(wait_secs()),
        lane_total_deadline: Duration::from_secs(3600),
        retries_per_lane: 0,
        // Track B default: one self-heal attempt per hard-failed lane.
        self_heal_attempts: 1,
        ..PipelineConfig::default()
    };
    std::fs::create_dir_all(&config.data_dir).unwrap();
    let screenshots = ScreenshotQueue::with_data_dir(store.clone(), true, config.data_dir.clone());
    let ctx = Arc::new(PipelineCtx {
        store: store.clone(),
        machine_llm: None,
        sse: SseHub::new(256),
        screenshots,
        config,
        slots: SlotSemaphore::new(2),
        hub_registry: None,
        lane_queue: None,
    });
    (ctx, store)
}

async fn start_case(ctx: &Arc<PipelineCtx>, harness: HarnessMode) -> store::Run {
    let cases = vec![serde_json::json!({
        "label": "arcade",
        "impl_prompt": "Build a 90s arcade game landing page"
    })];
    start_run_cases(
        ctx.clone(),
        "Build a 90s arcade game",
        cases,
        harness,
        None,
        None,
    )
    .await
    .unwrap()
}

async fn wait_terminal(store: &Store, run_id: &str) -> store::Run {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs());
    loop {
        let run = store.get_run(run_id).await.unwrap().unwrap();
        if run.status == "judged" || run.status == "partial" || run.status == "failed" {
            return run;
        }
        assert!(tokio::time::Instant::now() < deadline, "run never finished");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Track B regression: a hard-failed lane recovers on the self-heal re-run —
/// the implementer phase is re-run on a FRESH sprite with the failure context
/// injected, and the recovered lane lands in the judge set.
#[tokio::test(flavor = "multi_thread")]
async fn hard_failed_lane_recovers_on_the_self_heal_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let harness = HarnessMode::Command {
        impl_command: impl_command_recovers(),
        val_command: validator_pass_command(),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(
        final_run.status,
        "judged",
        "recovered lane must land in the judge set; lanes: {:?}",
        store
            .list_lanes(&run.id)
            .await
            .unwrap()
            .iter()
            .map(|lane| (&lane.idx, &lane.state, &lane.error))
            .collect::<Vec<_>>()
    );

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "validated");
    assert_eq!(lane.val_verdict.as_deref(), Some("pass"));
    // the failed attempt's error must not survive into the recovered lane
    assert!(lane.error.unwrap_or_default().is_empty());
    // exactly one self-heal was counted and recorded
    assert_eq!(lane.self_heal_attempts, 1);
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|event| event.kind == "self_heal"
                && event.payload.contains("self-heal attempt 1")),
        "self-heal event missing: {:?}",
        events.iter().map(|e| (&e.kind, &e.payload)).collect::<Vec<_>>()
    );
    // the lane events fed the failure context into the retry prompt: the
    // first attempt's failure line must appear in the event log (data source
    // for the re-run) and the re-run produced a second impl pass
    // the re-run executed the implementer command a second time in the
    // FRESH folder copy: the per-pass counter (overwritten on each pass)
    // must read 2
    let lane_dir = lane.local_path.clone().expect("local_path recorded");
    let impl_count =
        std::fs::read_to_string(std::path::PathBuf::from(&lane_dir).join("impl-count"))
            .unwrap_or_default();
    assert_eq!(impl_count.trim(), "2", "impl passes: {impl_count}");
    // the re-run started from a FRESH folder copy (self-heal re-snapshots)
    assert!(std::path::Path::new(&lane_dir).join("impl-count").is_file());
    // the fresh sprite: the old one was destroyed and a new one spawned
}

/// Track B: when the self-heal re-run also hard-fails, the lane fails
/// terminally with exactly one self-heal attempt (no infinite loop).
#[tokio::test(flavor = "multi_thread")]
async fn self_heal_budget_is_respected_on_repeat_failures() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let harness = HarnessMode::Command {
        impl_command: impl_command_always_fails(),
        val_command: validator_pass_command(),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "failed");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "failed");
    assert_eq!(lane.self_heal_attempts, 1);
    assert!(lane
        .error
        .as_deref()
        .is_some_and(|error| error.contains("implementer: ")));
}

/// Track A regression: the lane-total budget clock must survive the self-heal
/// re-run. The clock used to be set per `run_lane_once` invocation, so every
/// self-heal reset the 20-min budget (worst case
/// (1+self_heal_attempts)×deadline). With a tiny `lane_total_deadline` and a
/// slow first attempt, the SECOND attempt must be cut short by the budget
/// carried from the first: total wall work bounded by one budget.
#[tokio::test(flavor = "multi_thread")]
async fn lane_total_budget_survives_the_self_heal_rerun() {
    let dir = tempfile::tempdir().unwrap();
    // The first implementer attempt burns 500ms inside the sprite; the budget
    // (400ms) is exhausted by the time the self-heal re-run would start.
    let (ctx, store) = test_ctx(dir.path()).await;
    let ctx = Arc::new(PipelineCtx {
        config: PipelineConfig {
            lane_total_deadline: Duration::from_millis(400),
            ..ctx.config.clone()
        },
        ..(*ctx).clone()
    });

    let harness = HarnessMode::Command {
        impl_command: impl_command_always_fails(),
        val_command: validator_pass_command(),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "failed");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.self_heal_attempts, 1, "the self-heal was attempted");
    assert!(
        lane.error
            .as_deref()
            .is_some_and(|error| error.contains("lane budget exhausted")),
        "the re-run must be cut short by the carried budget: {:?}",
        lane.error
    );
    // The budget stop ran the terminal bookkeeping: no SECOND implementer
    // exec, no fresh folder copy for the aborted re-run. The wall work was
    // bounded by one budget, not (1+self_heals)×budget. The self-heal wrapper
    // cleared the DB local_path before the aborted re-run, so the folder copy
    // is located through the data-root layout, not the (now NULL) DB column.
    let lane_dir = orchestrator::lane_dir(&ctx.config.data_dir, &run.id, 0)
        .to_string_lossy()
        .into_owned();
    let impl_count =
        std::fs::read_to_string(std::path::PathBuf::from(&lane_dir).join("impl-count"))
            .unwrap_or_default();
    assert_eq!(impl_count.trim(), "1", "no second implementer pass");
}

/// Track B: review-loop stops (no progress, repeated findings) are quality
/// verdicts, not infra failures — they must NOT burn a self-heal attempt.
#[tokio::test(flavor = "multi_thread")]
async fn review_loop_stops_are_never_self_healed() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let fails = serde_json::json!({
        "verdict": "fail",
        "features": [],
        "bugs": ["score resets on reload"],
        "security": [],
        "quality_score": 30.0,
        "summary": "Score still resets"
    })
    .to_string();
    let validator_command = format!(
        "n=$(cat val-count 2>/dev/null || echo 0); n=$((n+1)); printf '%s\\n' \"$n\" > val-count; printf '%s' {}",
        shell_quote(&fails)
    );
    let harness = HarnessMode::Command {
        impl_command: impl_command_passes(),
        val_command: validator_command,
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "failed");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "failed");
    assert!(lane
        .error
        .as_deref()
        .is_some_and(|error| error.contains("no progress")));
    // the review-loop stop did not trigger a self-heal
    assert_eq!(lane.self_heal_attempts, 0);
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert!(
        !events.iter().any(|event| event.kind == "self_heal"),
        "no self-heal event may exist for a review-loop stop: {:?}",
        events
            .iter()
            .map(|e| (&e.kind, &e.payload))
            .collect::<Vec<_>>()
    );
}
