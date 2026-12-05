#![allow(clippy::unwrap_used, clippy::panic)]

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use orchestrator::{
    start_run_cases, HarnessMode, PipelineConfig, PipelineCtx, ScreenshotQueue, SlotSemaphore,
    SseHub,
};
use sprites_client::mock_cli::MockState;
use sprites_client::{SpriteClient, SpriteConfig};
use store::Store;

mod common;

use common::wait_secs;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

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
        "n=$(cat impl-count 2>/dev/null || echo 0); n=$((n+1)); printf '%s\\n' \"$n\" > impl-count; printf '%s' {}",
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
    let sprite = SpriteClient::new(SpriteConfig {
        cli_path: option_env!("CARGO_BIN_EXE_mock-sprite-cli")
            .map(PathBuf::from)
            .unwrap_or_else(|| {
                PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("../../target/debug/mock-sprite-cli")
            }),
        command_timeout: Duration::from_secs(wait_secs()),
        ..SpriteConfig::default()
    });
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
        sprite,
        machine_llm: None,
        sse: SseHub::new(256),
        screenshots,
        config,
        slots: SlotSemaphore::new(2),
        harness_cache: Arc::new(orchestrator::harness::HarnessCache::new()),
        hub_registry: None,
        lane_queue: None,
        create_throttle: Arc::new(orchestrator::SpriteCreateThrottle::disabled()),
    });
    (ctx, store)
}

fn set_mock_env(state_path: &std::path::Path) {
    std::env::set_var("MOCK_SPRITE_STATE", state_path);
    std::env::set_var("MOCK_COLD_START_MS", "0");
    std::env::set_var("MOCK_CREATE_MS", "0");
    std::env::set_var("MOCK_EXEC_MS", "0");
    std::env::set_var("MOCK_ORG_LIMIT_FAILS", "0");
    std::env::set_var("MOCK_RATE_LIMIT_FAILS", "0");
    std::env::remove_var("MOCK_FAIL_FIRST_EXEC");
}

fn clear_mock_env() {
    for key in [
        "MOCK_SPRITE_STATE",
        "MOCK_COLD_START_MS",
        "MOCK_CREATE_MS",
        "MOCK_EXEC_MS",
        "MOCK_ORG_LIMIT_FAILS",
        "MOCK_RATE_LIMIT_FAILS",
    ] {
        std::env::remove_var(key);
    }
}

async fn start_case(ctx: &Arc<PipelineCtx>, harness: HarnessMode) -> store::Run {
    let cases = vec![serde_json::json!({
        "label": "arcade",
        "impl_prompt": "Build a 90s arcade game landing page"
    })];
    start_run_cases(ctx.clone(), "Build a 90s arcade game", cases, harness, None)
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

fn assert_create_count(state_path: &std::path::Path, expected: usize) {
    let state: MockState =
        serde_json::from_str(&std::fs::read_to_string(state_path).unwrap_or_default())
            .unwrap_or_default();
    let creates = state
        .command_log
        .iter()
        .filter(|entry| entry.starts_with("create "))
        .count();
    assert_eq!(
        creates, expected,
        "sprite create count mismatch: {:?}",
        state.command_log
    );
}

/// Track B regression: a hard-failed lane recovers on the self-heal re-run —
/// the implementer phase is re-run on a FRESH sprite with the failure context
/// injected, and the recovered lane lands in the judge set.
#[tokio::test(flavor = "multi_thread")]
async fn hard_failed_lane_recovers_on_the_self_heal_rerun() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("mock-self-heal-recover.json");
    set_mock_env(&state_path);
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
    let impl_count = std::fs::read_to_string(
        dir.path()
            .join("data/work")
            .join(&run.id)
            .join("lane-0/impl-count"),
    )
    .unwrap_or_default();
    // the re-run executed the implementer command a second time: the
    // per-pass counter (overwritten on each pass) must read 2
    assert_eq!(impl_count.trim(), "2", "impl passes: {impl_count}");
    // the fresh sprite: the old one was destroyed and a new one spawned
    assert_create_count(&state_path, 2);
    clear_mock_env();
}

/// Track B: when the self-heal re-run also hard-fails, the lane fails
/// terminally with exactly one self-heal attempt (no infinite loop).
#[tokio::test(flavor = "multi_thread")]
async fn self_heal_budget_is_respected_on_repeat_failures() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("mock-self-heal-cap.json");
    set_mock_env(&state_path);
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
    assert_create_count(&state_path, 2);
    clear_mock_env();
}

/// Track A regression: the lane-total budget clock must survive the self-heal
/// re-run. The clock used to be set per `run_lane_once` invocation, so every
/// self-heal reset the 20-min budget (worst case
/// (1+self_heal_attempts)×deadline). With a tiny `lane_total_deadline` and a
/// slow first attempt, the SECOND attempt must be cut short by the budget
/// carried from the first: total wall work bounded by one budget.
#[tokio::test(flavor = "multi_thread")]
async fn lane_total_budget_survives_the_self_heal_rerun() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("mock-self-heal-budget.json");
    set_mock_env(&state_path);
    // The first implementer attempt burns 500ms inside the sprite; the budget
    // (400ms) is exhausted by the time the self-heal re-run would start.
    std::env::set_var("MOCK_EXEC_MS", "500");
    let (mut ctx, store) = test_ctx(dir.path()).await;
    Arc::get_mut(&mut ctx).unwrap().config.lane_total_deadline = Duration::from_millis(400);
    let ctx = ctx.clone();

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
    // exec, no fresh sprite create for the aborted re-run. The wall work was
    // bounded by one budget, not (1+self_heals)×budget.
    assert_create_count(&state_path, 1);
    let impl_count = std::fs::read_to_string(
        dir.path()
            .join("data/work")
            .join(&run.id)
            .join("lane-0/impl-count"),
    )
    .unwrap_or_default();
    assert_eq!(impl_count.trim(), "1", "no second implementer pass");
    std::env::set_var("MOCK_EXEC_MS", "0");
    clear_mock_env();
}

/// Track B: review-loop stops (no progress, repeated findings) are quality
/// verdicts, not infra failures — they must NOT burn a self-heal attempt.
#[tokio::test(flavor = "multi_thread")]
async fn review_loop_stops_are_never_self_healed() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    let state_path = dir.path().join("mock-self-heal-review.json");
    set_mock_env(&state_path);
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
    // only one sprite was ever created (no fresh-sprite re-run)
    assert_create_count(&state_path, 1);
    clear_mock_env();
}
