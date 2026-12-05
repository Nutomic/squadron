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

fn canned_impl() -> String {
    serde_json::json!({
        "summary": "Implemented arcade page",
        "files": 3,
        "run_command": "python3 -m http.server 8080",
        "done": true,
        "blockers": []
    })
    .to_string()
}

fn impl_command() -> String {
    format!(
        "printf '%s\\n' pass >> impl-history; printf '%s' {}",
        shell_quote(&canned_impl())
    )
}

fn report(
    verdict: &str,
    bugs: &[&str],
    security: &[&str],
    quality_score: f64,
    summary: &str,
) -> String {
    serde_json::json!({
        "verdict": verdict,
        "features": [],
        "bugs": bugs,
        "security": security,
        "quality_score": quality_score,
        "summary": summary
    })
    .to_string()
}

fn validator_command(reports: &[String]) -> String {
    let mut cases = String::new();
    for (i, report) in reports.iter().enumerate() {
        cases.push_str(&format!(
            "{} ) printf '%s' {} ;; ",
            i + 1,
            shell_quote(report)
        ));
    }
    let fallback = reports
        .last()
        .map(|value| shell_quote(value))
        .unwrap_or_else(|| "''".to_owned());
    format!(
        "n=$(cat val-count 2>/dev/null || echo 0); n=$((n+1)); printf '%s\\n' \"$n\" > val-count; case \"$n\" in {cases}*) printf '%s' {fallback} ;; esac"
    )
}

async fn test_ctx(dir: &std::path::Path) -> (Arc<PipelineCtx>, Store) {
    test_ctx_with_budget(dir, Duration::from_secs(3600)).await
}

async fn test_ctx_with_budget(
    dir: &std::path::Path,
    lane_total_deadline: Duration,
) -> (Arc<PipelineCtx>, Store) {
    // F34: file-backed unique DB — an idle-reaped in-memory pool reopens an
    // EMPTY database under load ("no such table: runs").
    let store = common::migrated_store_in(dir).await;
    let config = PipelineConfig {
        n_lanes: 1,
        max_running_slots: 2,
        test_mode: true,
        data_dir: dir.join("data"),
        // Load-tolerant ceilings (F34): the local execs are instant, but
        // under 20-binary parallel load a 30s/15s deadline fired before
        // output arrived, failing lanes with "deadline exceeded" and
        // flipping the expected run status.
        impl_deadline: Duration::from_secs(wait_secs()),
        val_deadline: Duration::from_secs(wait_secs()),
        judge_deadline: Duration::from_secs(wait_secs()),
        lane_total_deadline,
        retries_per_lane: 0,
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

fn event_count(events: &[store::LaneEvent], kind: &str) -> usize {
    events.iter().filter(|event| event.kind == kind).count()
}

async fn impl_passes(store: &Store, run_id: &str) -> usize {
    let lane_dir = store
        .get_lane(run_id, 0)
        .await
        .unwrap()
        .unwrap()
        .local_path
        .unwrap_or_default();
    let path = std::path::PathBuf::from(lane_dir).join("impl-history");
    std::fs::read_to_string(path)
        .unwrap_or_default()
        .lines()
        .filter(|line| !line.is_empty())
        .count()
}

#[tokio::test(flavor = "multi_thread")]
async fn fail_then_pass_runs_one_revision_in_the_same_lane_folder() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let harness = HarnessMode::Command {
        impl_command: impl_command(),
        val_command: validator_command(&[
            report(
                "fail",
                &["score resets on reload"],
                &[],
                42.0,
                "Found a scoring defect",
            ),
            report("pass", &[], &[], 88.0, "Score now persists after reload"),
        ]),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(
        final_run.status,
        "judged",
        "lanes: {:?}",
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
    assert_eq!(lane.revisions, 1);
    assert_eq!(lane.val_verdict.as_deref(), Some("pass"));
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert_eq!(event_count(&events, "revision_prompt_sent"), 1);
    assert_eq!(event_count(&events, "revision_done"), 1);
    assert!(events
        .iter()
        .any(|event| event.kind == "state" && event.payload == "revising"));
    assert!(events
        .iter()
        .any(|event| event.kind == "revision_done" && event.payload == r#"{"revision":1}"#));
    assert_eq!(impl_passes(&store, &run.id).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn repeated_findings_stop_after_one_revision() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let fails = report(
        "fail",
        &["score resets on reload"],
        &[],
        30.0,
        "Score still resets",
    );
    let harness = HarnessMode::Command {
        impl_command: impl_command(),
        val_command: validator_command(&[fails.clone(), fails]),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "failed");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "failed");
    assert_eq!(lane.revisions, 1);
    assert!(lane
        .error
        .as_deref()
        .is_some_and(|error| error.contains("no progress")));
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert_eq!(event_count(&events, "revision_prompt_sent"), 1);
    assert_eq!(event_count(&events, "revision_done"), 1);
    assert_eq!(impl_passes(&store, &run.id).await, 2);
}

#[tokio::test(flavor = "multi_thread")]
async fn distinct_findings_stop_at_two_revisions() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let harness = HarnessMode::Command {
        impl_command: impl_command(),
        val_command: validator_command(&[
            report(
                "fail",
                &["score resets on reload"],
                &[],
                40.0,
                "First defect",
            ),
            report("fail", &["dead faq link"], &[], 35.0, "Second defect"),
            report("fail", &["missing favicon"], &[], 30.0, "Third defect"),
        ]),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "failed");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "failed");
    assert_eq!(lane.revisions, 2);
    assert!(lane
        .error
        .as_deref()
        .is_some_and(|error| error.contains("after 2 revisions")));
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert_eq!(event_count(&events, "revision_prompt_sent"), 2);
    assert_eq!(event_count(&events, "revision_done"), 2);
    assert!(events
        .iter()
        .any(|event| event.kind == "revision_done" && event.payload == r#"{"revision":2}"#));
    assert_eq!(impl_passes(&store, &run.id).await, 3);
}

/// Track A regression: a tiny lane_total_deadline must stop the review loop
/// at the budget — the lane exits through the "lane budget exhausted" stop
/// path (excluded from the judge set) instead of burning MAX_REVISIONS
/// revision passes. The budget only pre-empts NEW phases, so the first
/// implementer attempt (checked at ~0ms elapsed) always runs; slow local
/// execs (sleep 0.4 per phase) push every later phase past the 800ms budget.
#[tokio::test(flavor = "multi_thread")]
async fn tiny_lane_total_deadline_stops_the_review_loop_at_the_budget() {
    let dir = tempfile::tempdir().unwrap();
    // Every mock exec takes ~400ms of wall time: impl + validator together
    // overrun the 800ms lane budget, so the budget fires before any revision
    // pass can start (and only degrades to an earlier stop under load, which
    // the assertions tolerate).
    let (ctx, store) = test_ctx_with_budget(dir.path(), Duration::from_millis(800)).await;

    let harness = HarnessMode::Command {
        impl_command: format!("sleep 0.4; {}", impl_command()),
        // Three distinct failing reports: without the budget this is the
        // "after 2 revisions" stop (two full revision passes).
        val_command: format!(
            "sleep 0.4; {}",
            validator_command(&[
                report(
                    "fail",
                    &["score resets on reload"],
                    &[],
                    40.0,
                    "First defect",
                ),
                report("fail", &["dead faq link"], &[], 35.0, "Second defect"),
                report("fail", &["missing favicon"], &[], 30.0, "Third defect"),
            ])
        ),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "failed");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "failed");
    assert_eq!(lane.revisions, 0);
    let error = lane.error.unwrap_or_default();
    assert!(
        error.contains("lane budget exhausted"),
        "error must name the budget stop, got: {error}"
    );
    assert!(
        !error.contains("after 2 revisions") && !error.contains("no progress"),
        "the lane must stop at the budget, not at the review-loop caps: {error}"
    );
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert_eq!(event_count(&events, "revision_prompt_sent"), 0);
    assert_eq!(event_count(&events, "revision_done"), 0);
    assert!(events
        .iter()
        .any(|event| event.kind == "log" && event.payload.contains("lane budget exhausted")));
    // The budget never aborts a phase mid-flight: the first implementer
    // attempt (budget-checked at ~0ms) always completes; at most one
    // validator attempt starts, and no revision pass ever does.
    assert!(impl_passes(&store, &run.id).await <= 1);
    let lane_dir = store
        .get_lane(&run.id, 0)
        .await
        .unwrap()
        .unwrap()
        .local_path
        .unwrap_or_default();
    let val_count = std::fs::read_to_string(std::path::PathBuf::from(lane_dir).join("val-count"))
        .unwrap_or_default();
    let val_attempts: usize = val_count.trim().parse().unwrap_or(0);
    assert!(val_attempts <= 1, "validator attempts: {val_attempts}");
}

#[tokio::test(flavor = "multi_thread")]
async fn fail_without_affirmative_findings_does_not_revise() {
    let dir = tempfile::tempdir().unwrap();
    let (ctx, store) = test_ctx(dir.path()).await;

    let harness = HarnessMode::Command {
        impl_command: impl_command(),
        val_command: validator_command(&[report(
            "fail",
            &[],
            &[],
            45.0,
            "cannot verify from evidence",
        )]),
    };
    let run = start_case(&ctx, harness).await;
    let final_run = wait_terminal(&store, &run.id).await;
    assert_eq!(final_run.status, "judged");

    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(lane.state, "validated");
    assert_eq!(lane.revisions, 0);
    assert_eq!(lane.val_verdict.as_deref(), Some("pass"));
    assert_eq!(lane.val_quality, Some(45.0));
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    assert_eq!(event_count(&events, "revision_prompt_sent"), 0);
    assert_eq!(event_count(&events, "revision_done"), 0);
    assert!(events
        .iter()
        .any(|event| event.kind == "log" && event.payload.contains("unverifiable pass")));
    assert_eq!(impl_passes(&store, &run.id).await, 1);
}
