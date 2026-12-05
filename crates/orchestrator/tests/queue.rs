#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

//! Wave D integration tests: the global lane-slot queue (FIFO promotion),
//! now on the LOCAL execution path (each lane is a folder copy).

use std::collections::HashMap;
use std::sync::Arc;
use std::time::Duration;

use orchestrator::{
    queue, HarnessMode, HubRegistry, LaneQueue, PipelineConfig, PipelineCtx, RunRequest,
    ScreenshotQueue, SlotSemaphore, SseHub,
};
use store::Store;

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

fn canned_val() -> String {
    serde_json::json!({
        "verdict": "pass",
        "features": ["game loop", "score"],
        "bugs": [],
        "security": "no issues found",
        "quality_score": 88.5,
        "summary": "Detailed validation: implementation matches claims and serves content."
    })
    .to_string()
}

struct TestEnv {
    ctx: Arc<PipelineCtx>,
    store: Store,
    _tmp: tempfile::TempDir,
}

fn harness_for(impl_body: &str) -> HarnessMode {
    let prefix = if impl_body.is_empty() {
        String::new()
    } else {
        format!("{impl_body}; ")
    };
    HarnessMode::Command {
        impl_command: format!(
            "{prefix}echo '<h1>hi</h1>' > index.html; echo '{}'",
            canned_impl().replace('\'', "'\\''")
        ),
        val_command: format!("echo '{}'", canned_val().replace('\'', "'\\''")),
    }
}

async fn setup(config: PipelineConfig) -> TestEnv {
    let dir = tempfile::tempdir().unwrap();
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();

    std::fs::create_dir_all(&config.data_dir).unwrap();
    let screenshots = ScreenshotQueue::with_data_dir(store.clone(), true, config.data_dir.clone());
    let slots = SlotSemaphore::new(config.max_running_slots);
    let hub = SseHub::new(256);
    let hub_registry: HubRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
    let queue = Arc::new(LaneQueue::new());
    queue::spawn_dispatcher(queue.clone());
    let ctx = Arc::new(PipelineCtx {
        store: store.clone(),
        machine_llm: None, // fallback judge
        sse: hub.clone(),
        screenshots,
        config,
        slots,
        hub_registry: Some(hub_registry.clone()),
        lane_queue: Some(queue.clone()),
    });
    TestEnv {
        ctx,
        store,
        _tmp: dir,
    }
}

fn base_config(dir: &std::path::Path) -> PipelineConfig {
    PipelineConfig {
        n_lanes: 3,
        test_mode: true,
        data_dir: dir.join("data"),
        impl_deadline: Duration::from_secs(30),
        val_deadline: Duration::from_secs(30),
        judge_deadline: Duration::from_secs(15),
        ..PipelineConfig::default()
    }
}

async fn wait_run_status(store: &Store, run_id: &str, statuses: &[&str], secs: u64) -> String {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let r = store.get_run(run_id).await.unwrap().unwrap();
        if statuses.contains(&r.status.as_str()) {
            return r.status;
        }
        if tokio::time::Instant::now() > deadline {
            panic!(
                "timeout waiting for run {run_id} status in {statuses:?}; last={}",
                r.status
            );
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

/// Wave D: two runs totalling more than 8 lanes — the second run enters
/// `queued` status and is FIFO-promoted once the first run's lanes free slots.
#[tokio::test(flavor = "multi_thread")]
async fn two_runs_over_pool_second_queued_then_promoted() {
    let dir = tempfile::tempdir().unwrap();
    let env = setup(base_config(dir.path())).await;
    let TestEnv { ctx, store, .. } = &env;

    // Run A: 8 slow lanes hold the whole 8-slot pool.
    let req_a = RunRequest {
        brief: "slow run".to_owned(),
        n_lanes: 8,
        harness: harness_for("sleep 1"),
        target_dir: None,
    };
    let run_a = orchestrator::start_run(ctx.clone(), req_a).await.unwrap();
    assert_eq!(run_a.status, "running");

    // wait until every lane of A is running (holding slots)
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let lanes = store.list_lanes(&run_a.id).await.unwrap();
        if lanes.len() == 8 && lanes.iter().all(|l| l.state == "running") {
            break;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "lanes never started: {:?}",
            lanes.iter().map(|l| (&l.idx, &l.state)).collect::<Vec<_>>()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    // Run B: 3 more lanes cannot fit (0 free slots) -> queued in the DB.
    let req_b = RunRequest {
        brief: "queued run".to_owned(),
        n_lanes: 3,
        harness: harness_for(""),
        target_dir: None,
    };
    let run_b = orchestrator::start_run(ctx.clone(), req_b).await.unwrap();
    assert_eq!(
        run_b.status, "queued",
        "B must be queued while A holds the pool"
    );
    let queued = store.list_queued_runs().await.unwrap();
    assert!(queued.iter().any(|r| r.id == run_b.id));

    // A's lanes finish (and later B is promoted); both runs must be judged.
    wait_run_status(&env.store, &run_a.id, &["judged", "partial", "failed"], 60).await;
    wait_run_status(&env.store, &run_b.id, &["judged", "partial", "failed"], 60).await;
    let final_b = env.store.get_run(&run_b.id).await.unwrap().unwrap();
    assert_eq!(
        final_b.status, "judged",
        "queued run B must be promoted and judged"
    );
    // the promotion left an audit trail on lane 0
    let events = env.store.list_lane_events(&run_b.id, 0).await.unwrap();
    assert!(
        events
            .iter()
            .any(|e| e.payload.contains("run promoted from queue")),
        "promotion must be logged: {:?}",
        events.iter().map(|e| &e.payload).collect::<Vec<_>>()
    );
}

/// Wave D: the FIFO dispatcher must never skip a head that does not fit: a
/// 9-lane run (larger than the 8-slot pool) queued behind a full pool stays
/// queued until the pool is completely free.
#[tokio::test(flavor = "multi_thread")]
async fn oversized_run_waits_for_fully_free_pool() {
    let dir = tempfile::tempdir().unwrap();
    let env = setup(base_config(dir.path())).await;
    let TestEnv { ctx, store, .. } = &env;

    // Fill 3 of 8 slots with a slow 3-lane run.
    let req_a = RunRequest {
        brief: "small run".to_owned(),
        n_lanes: 3,
        harness: harness_for("sleep 1"),
        target_dir: None,
    };
    let run_a = orchestrator::start_run(ctx.clone(), req_a).await.unwrap();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    loop {
        let lanes = store.list_lanes(&run_a.id).await.unwrap();
        if lanes.len() == 3 && lanes.iter().all(|l| l.state == "running") {
            break;
        }
        assert!(tokio::time::Instant::now() < deadline);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    // 9 lanes > 8 slots: must queue even though 5 slots are free.
    let req_b = RunRequest {
        brief: "oversized run".to_owned(),
        n_lanes: 9,
        harness: harness_for(""),
        target_dir: None,
    };
    let run_b = orchestrator::start_run(ctx.clone(), req_b).await.unwrap();
    assert_eq!(
        run_b.status, "queued",
        "oversized run queues unless the pool is fully free"
    );

    wait_run_status(&env.store, &run_a.id, &["judged", "partial", "failed"], 60).await;
    wait_run_status(&env.store, &run_b.id, &["judged", "partial", "failed"], 60).await;
    let final_b = env.store.get_run(&run_b.id).await.unwrap().unwrap();
    assert_eq!(final_b.status, "judged");
}
