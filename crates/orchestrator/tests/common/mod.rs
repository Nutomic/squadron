//! Shared test-only helpers for the orchestrator integration binaries.
#![allow(clippy::unwrap_used, clippy::expect_used, dead_code)] // test code; each binary uses a subset

use std::time::Duration;

use orchestrator::HubRegistry;

/// Wall-clock ceiling (seconds) for "wait until the run finishes" loops.
///
/// Generous by default: the full suite runs 20+ test binaries in parallel on
/// an 8-core box, and a healthy mock-driven run can burn minutes of wall time
/// under that load (a 60s ceiling produced false failures at ~294s binary
/// runtime). This only raises the ceiling — it adds no sleeps, so a run that
/// finishes in seconds still finishes in seconds. Override with
/// `SWARM_TEST_WAIT_SECS` for a tighter local loop.
pub fn wait_secs() -> u64 {
    std::env::var("SWARM_TEST_WAIT_SECS")
        .ok()
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|&s| s > 0)
        .unwrap_or(600)
}

/// Migrated store on a UNIQUE file-backed DB under `dir` (each test owns a
/// tempdir). `Store::connect_in_memory` pools a single `sqlite::memory:`
/// connection; sqlx's idle reaper (600s default) closes it when a loaded run
/// starves the test for that long, and the re-opened connection finds an
/// EMPTY in-memory database — later queries panic with `no such table: runs`
/// (the dialog.rs failure at ~601s binary runtime). A file-backed DB survives
/// connection recycling, and sqlx's default 5s busy_timeout absorbs sqlite
/// contention between the parallel test binaries.
#[allow(dead_code)] // used by the wave suites only
pub async fn migrated_store_in(dir: &std::path::Path) -> store::Store {
    let db = dir.join("squadron-test.db");
    let store = store::Store::connect(&format!("sqlite://{}?mode=rwc", db.display()))
        .await
        .expect("connect file-backed test store");
    store
        .migrate()
        .await
        .expect("migrate file-backed test store");
    store
}

/// Bounded, event-driven wait for the hub registry to drain a terminal run's
/// channel (audit R3 finding 5).
///
/// `drop_hub` runs inside the spawned pipeline task AFTER the run's DB status
/// flips terminal, so on a loaded runner the test can observe `judged`/`failed`
/// while the cleanup step has not been scheduled yet (the CI drain-race: the
/// real-mode suite failed only on 2-core GitHub runners). The fast path never
/// sleeps; polls every ~250ms only while the channel is still registered, and
/// fails only if it never drains.
#[allow(dead_code)] // used by the real_mode/smoke suites only
pub async fn wait_hub_drained(registry: &HubRegistry, run_id: &str) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs());
    loop {
        if !registry.read().await.contains_key(run_id) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "hub registry never drained the terminal run's channel: {run_id}"
        );
        tokio::time::sleep(Duration::from_millis(250)).await;
    }
}

// --- Squadron Lab step 1: local-execution test helpers --------------------

use orchestrator::{PipelineConfig, PipelineCtx, ScreenshotQueue, SlotSemaphore, SseHub};
use std::sync::Arc;

/// Canned implementer output (schema-valid ImplementerOutput JSON).
pub fn canned_impl() -> String {
    serde_json::json!({
        "summary": "Implemented arcade page",
        "files": 3,
        "run_command": "python3 -m http.server 8080",
        "done": true,
        "blockers": []
    })
    .to_string()
}

/// Canned validator output (schema-valid ValidatorOutput JSON, verdict pass).
pub fn canned_val() -> String {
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

/// A local-execution test context: no sprite client, no machine LLM (the
/// judge uses the deterministic fallback), test-mode screenshot queue.
#[allow(clippy::too_many_arguments)]
pub async fn test_ctx(
    dir: &std::path::Path,
    n_lanes: usize,
    retries: usize,
    impl_deadline_secs: u64,
    val_deadline_secs: u64,
) -> Arc<PipelineCtx> {
    let store = migrated_store_in(dir).await;
    let config = PipelineConfig {
        n_lanes,
        max_running_slots: 10,
        test_mode: true,
        data_dir: dir.join("data"),
        impl_deadline: Duration::from_secs(impl_deadline_secs),
        val_deadline: Duration::from_secs(val_deadline_secs),
        judge_deadline: Duration::from_secs(15),
        retries_per_lane: retries,
        ..PipelineConfig::default()
    };
    std::fs::create_dir_all(&config.data_dir).unwrap();
    let screenshots = ScreenshotQueue::with_data_dir(store.clone(), true, config.data_dir.clone());
    let slots = SlotSemaphore::new(config.max_running_slots);
    Arc::new(PipelineCtx {
        store: store.clone(),
        machine_llm: None,
        sse: SseHub::new(256),
        screenshots,
        config,
        slots,
        hub_registry: None,
        lane_queue: None,
    })
}

/// Bounded wait for a run to reach a terminal status.
pub async fn wait_run_terminal(store: &store::Store, run_id: &str, secs: u64) -> store::Run {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(secs);
    loop {
        let r = store.get_run(run_id).await.unwrap().unwrap();
        if r.status == "judged" || r.status == "partial" || r.status == "failed" {
            return r;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timeout waiting for run {run_id} to finish (status={})",
            r.status
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}
