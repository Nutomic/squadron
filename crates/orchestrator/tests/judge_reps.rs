#![allow(clippy::unwrap_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

//! Track C multi-rep judge regressions: the primary rung judges the same
//! validated lane set `judge_reps` times, every rep independently passes the
//! gate + injection scan, the first gated rep is the operative verdict, and
//! each gated rep's winner lane is persisted so the run page can show the
//! agreement rate.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

use axum::extract::{Json as AxumJson, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use llm_gateway::{MachineLlmClient, JUDGE_MODEL};
use orchestrator::{
    HarnessMode, PipelineConfig, PipelineCtx, RunRequest, ScreenshotQueue, SlotSemaphore, SseHub,
};
use serde_json::{json, Value};
use sprites_client::{SpriteClient, SpriteConfig};
use store::Store;

mod common;

use common::wait_secs;

#[derive(Clone, Copy)]
enum Failure {
    /// Every judge call answers with a clean schema-valid verdict.
    Clean,
    /// The primary judge rung answers 400 for every call except the very
    /// first — rep 1 gates, later reps must not count.
    PrimaryAfterFirst,
    /// The first judge call answers 400 immediately (rep 0 fails fast); every
    /// later call never answers — used to prove the whole rep loop is bounded
    /// by one overall judge deadline.
    FirstFastThenHang,
}

#[derive(Default)]
struct StubState {
    bodies: std::sync::Mutex<Vec<Value>>,
    judge_calls: std::sync::Mutex<usize>,
}

fn cases_json() -> String {
    json!({"cases": [
        {"label": "case-0", "impl_prompt": "Build case 0: a small page on port 8080."},
        {"label": "case-1", "impl_prompt": "Build case 1: a small page on port 8080."}
    ]})
    .to_string()
}

fn judge_json_for(body: &Value) -> Value {
    let lane_count = body.to_string().matches("lane_idx").count().max(1);
    let ranking: Vec<usize> = (0..lane_count).collect();
    json!({
        "ranking": ranking,
        "winner": 0,
        "verdict_card": "Case 0 wins. Well built.",
        "reasons": ["stub judge picked the first lane"],
        "case_fulfillment": {"state": "unverifiable", "evidence": "stub judge has no real evidence"}
    })
}

fn router(state: Arc<StubState>, failure: Failure) -> Router {
    Router::new()
        .route(
            "/chat/completions",
            post(move |State(st): State<Arc<StubState>>, AxumJson(body): AxumJson<Value>| async move {
                st.bodies.lock().unwrap().push(body.clone());
                let system = body["messages"]
                    .as_array()
                    .and_then(|msgs| msgs.first())
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or_default();
                if system.contains("brief decomposer") {
                    return (
                        StatusCode::OK,
                        Json(json!({
                            "choices": [{"index": 0, "message": {"role": "assistant", "content": cases_json()}, "finish_reason": "stop"}],
                            "usage": {"opencode": {"allowance": {"usd": 0.01}}}
                        })),
                    );
                }
                let model = body["model"].as_str().unwrap_or_default();
                let judge_call_n = {
                    let mut n = st.judge_calls.lock().unwrap();
                    *n += 1;
                    *n
                };
                let reject = match failure {
                    Failure::Clean => false,
                    Failure::PrimaryAfterFirst => {
                        model == JUDGE_MODEL && judge_call_n > 1
                    }
                    Failure::FirstFastThenHang => judge_call_n == 1,
                };
                if matches!(failure, Failure::FirstFastThenHang) && !reject {
                    // Never answer: the per-attempt timeout (and the overall
                    // rep-loop deadline under test) must cut it off.
                    tokio::time::sleep(Duration::from_secs(60)).await;
                }
                if reject {
                    return (
                        StatusCode::BAD_REQUEST,
                        Json(json!({
                            "error": {"type": "invalid_request"},
                            "message": "Upstream request failed: [invalid_request] the request is invalid"
                        })),
                    );
                }
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": judge_json_for(&body).to_string()}, "finish_reason": "stop"}],
                        "usage": {"opencode": {"allowance": {"usd": 0.02}}}
                    })),
                )
            }),
        )
        .with_state(state)
}

async fn spawn_stub(failure: Failure) -> (String, Arc<StubState>) {
    let state = Arc::new(StubState::default());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let served = state.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router(served, failure)).await;
    });
    (format!("http://{addr}/chat/completions"), state)
}

fn judge_calls(state: &StubState) -> Vec<Value> {
    state
        .bodies
        .lock()
        .unwrap()
        .iter()
        .filter(|body| {
            !body["messages"][0]["content"]
                .as_str()
                .unwrap_or_default()
                .contains("brief decomposer")
        })
        .cloned()
        .collect()
}

fn canned_impl() -> String {
    json!({
        "summary": "Implemented the case page",
        "files": 3,
        "run_command": "python3 -m http.server 8080",
        "done": true,
        "blockers": []
    })
    .to_string()
}

fn canned_val() -> String {
    json!({
        "verdict": "pass",
        "features": ["the case page"],
        "bugs": [],
        "security": "ok",
        "quality_score": 80.0,
        "summary": "Detailed validation: implementation matches claims and serves content."
    })
    .to_string()
}

async fn test_ctx(dir: &std::path::Path, endpoint: &str, judge_reps: usize) -> Arc<PipelineCtx> {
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
        n_lanes: 2,
        max_running_slots: 10,
        retries_per_lane: 0,
        judge_reps,
        test_mode: true,
        data_dir: dir.join("data"),
        impl_deadline: Duration::from_secs(wait_secs()),
        val_deadline: Duration::from_secs(wait_secs()),
        judge_deadline: Duration::from_secs(wait_secs()),
        ..PipelineConfig::default()
    };
    std::fs::create_dir_all(&config.data_dir).unwrap();
    let screenshots = ScreenshotQueue::with_data_dir(store.clone(), true, config.data_dir.clone());
    Arc::new(PipelineCtx {
        store,
        sprite,
        machine_llm: Some(Arc::new(MachineLlmClient::new("test-key", endpoint))),
        sse: SseHub::new(256),
        screenshots,
        config,
        slots: SlotSemaphore::new(10),
        harness_cache: Arc::new(orchestrator::harness::HarnessCache::new()),
        hub_registry: None,
        lane_queue: None,
        create_throttle: Arc::new(orchestrator::SpriteCreateThrottle::disabled()),
    })
}

async fn start(ctx: Arc<PipelineCtx>) -> store::Run {
    orchestrator::start_run(
        ctx,
        RunRequest {
            brief: "Build 2 case pages".to_owned(),
            n_lanes: 2,
            harness: HarnessMode::Command {
                impl_command: format!("echo '{}'", canned_impl().replace('\'', "'\\''")),
                val_command: format!("echo '{}'", canned_val().replace('\'', "'\\''")),
            },
        },
    )
    .await
    .unwrap()
}

async fn wait_run(store: &Store, run_id: &str) -> store::Run {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs());
    loop {
        let run = store.get_run(run_id).await.unwrap().unwrap();
        if run.status == "judged" || run.status == "partial" || run.status == "failed" {
            return run;
        }
        assert!(tokio::time::Instant::now() < deadline, "run did not finish");
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

fn env_setup(dir: &std::path::Path) {
    std::env::set_var("MOCK_SPRITE_STATE", dir.join("mock-state.json"));
    std::env::set_var("MOCK_COLD_START_MS", "0");
    std::env::set_var("MOCK_CREATE_MS", "0");
    std::env::set_var("MOCK_EXEC_MS", "0");
}

async fn assert_rung(store: &Store, run: &store::Run, label: &str) {
    let expected = format!("judge_rung: {label}");
    // persist_judge_verdict marks the run terminal (finish_run) BEFORE it
    // appends the per-lane audit events, so `wait_run` can return between the
    // two writes — poll until every lane carries the rung event instead of
    // reading the event log once.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(wait_secs());
    loop {
        let mut missing: Vec<i64> = Vec::new();
        for lane in store.list_lanes(&run.id).await.unwrap() {
            let events = store
                .list_lane_events(&run.id, lane.idx)
                .await
                .unwrap_or_default();
            if !events.iter().any(|e| e.payload == expected) {
                missing.push(lane.idx);
            }
        }
        if missing.is_empty() {
            break;
        }
        let mut debug: Vec<(i64, Vec<String>)> = Vec::new();
        for l in store.list_lanes(&run.id).await.unwrap() {
            debug.push((
                l.idx,
                store
                    .list_lane_events(&run.id, l.idx)
                    .await
                    .unwrap_or_default()
                    .iter()
                    .map(|e| e.payload.clone())
                    .collect(),
            ));
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "lanes {missing:?} missing {expected}: {debug:?}"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// Every rep of a clean judge is recorded: N winner entries in the run's
/// verdicts JSON and a full agreement rate on the operative winner.
#[tokio::test(flavor = "multi_thread")]
async fn all_clean_reps_are_recorded_with_full_agreement() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    env_setup(dir.path());
    let (endpoint, stub) = spawn_stub(Failure::Clean).await;
    let ctx = test_ctx(dir.path(), &endpoint, 3).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    assert_eq!(final_run.winner_lane, Some(0));
    assert_eq!(judge_calls(&stub).len(), 3, "one primary call per rep");
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        store::parse_judge_verdicts(&verdicts),
        vec![
            store::JudgeRepRecord {
                winner: Some(0),
                rung: Some("glm-5.3-flash+images".to_owned())
            };
            3
        ]
    );
    assert_eq!(
        store::judge_agreement_label(&verdicts, Some(0)),
        "3/3",
        "all reps agree with the operative winner"
    );
    assert_eq!(
        store::judge_agreement_parts(&verdicts, Some(0)),
        ("3/3".to_owned(), Some("glm-5.3-flash+images".to_owned())),
        "the gallery line carries the operative rung"
    );
    assert_rung(&store, &final_run, "glm-5.3-flash+images").await;
}

/// One gated rep is enough: later reps that fail gating just don't count —
/// the run keeps rep 1's operative verdict and records exactly one entry.
#[tokio::test(flavor = "multi_thread")]
async fn one_gated_rep_suffices_and_failed_reps_do_not_count() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    env_setup(dir.path());
    let (endpoint, stub) = spawn_stub(Failure::PrimaryAfterFirst).await;
    let ctx = test_ctx(dir.path(), &endpoint, 3).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    assert_eq!(final_run.winner_lane, Some(0));
    let calls = judge_calls(&stub);
    assert_eq!(
        calls.len(),
        3,
        "rep 1 gates on call 1; reps 2 and 3 each fail their primary call: {calls:?}"
    );
    assert_eq!(calls[0]["model"], json!(JUDGE_MODEL));
    assert_eq!(calls[1]["model"], json!(JUDGE_MODEL));
    assert_eq!(calls[2]["model"], json!(JUDGE_MODEL));
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        store::parse_judge_verdicts(&verdicts),
        vec![store::JudgeRepRecord {
            winner: Some(0),
            rung: Some("glm-5.3-flash+images".to_owned())
        }],
        "only the gated rep is recorded, with its rung"
    );
    assert_eq!(
        store::judge_agreement_label(&verdicts, Some(0)),
        "1/1",
        "single valid rep is trivially in full agreement"
    );
    assert_rung(&store, &final_run, "glm-5.3-flash+images").await;
    assert_eq!(
        final_run.judge_verdict.as_deref(),
        Some("Case 0 wins. Well built."),
        "rep 1's verdict is the operative one"
    );
}

/// F38: the whole rep loop is bounded by ONE overall judge deadline. Rep 0
/// fails fast; reps 1.. hang forever. Without the overall bound the loop
/// would spend rep 0's ladder budget plus `deadline / 2` per hanging rep;
/// with it, no rep beyond the first hanging one is ever attempted and the
/// wall time stays within a single deadline (plus settle margin).
#[tokio::test(flavor = "multi_thread")]
async fn overall_deadline_bounds_the_rep_loop() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    env_setup(dir.path());
    let (endpoint, stub) = spawn_stub(Failure::FirstFastThenHang).await;
    let mut ctx = test_ctx(dir.path(), &endpoint, 3).await;
    Arc::get_mut(&mut ctx).unwrap().config.judge_deadline = Duration::from_secs(3);
    let store = ctx.store.clone();
    let started = std::time::Instant::now();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;
    let elapsed = started.elapsed();

    // Rep 0's primary rung answered 400 and its text rung hung until the
    // per-rung timeout; rep 1 hung; the overall deadline cut the loop —
    // rep 2 was never attempted (3 calls, not 4).
    let calls = judge_calls(&stub);
    assert_eq!(
        calls.len(),
        3,
        "rep 0 burned both rungs, rep 1 hung, rep 2 never started: {calls:?}"
    );
    assert!(
        elapsed < Duration::from_secs(4),
        "rep loop must fit in ONE judge deadline (+ settle margin), took {elapsed:?}"
    );
    assert_eq!(final_run.status, "judged");
    assert_rung(&store, &final_run, "deterministic_fallback").await;
    assert_eq!(
        final_run.judge_verdict.as_deref(),
        Some("Winner selected by fallback. Criteria met."),
        "overall timeout degrades exactly like the judge-timeout path"
    );
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(verdicts, "[]", "no rep gated -> no verdict entries");
}

/// `judge_reps = 1` restores the single-shot ladder behavior exactly.
#[tokio::test(flavor = "multi_thread")]
async fn judge_reps_one_is_the_single_shot_behavior() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();
    env_setup(dir.path());
    let (endpoint, stub) = spawn_stub(Failure::Clean).await;
    let ctx = test_ctx(dir.path(), &endpoint, 1).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    assert_eq!(judge_calls(&stub).len(), 1, "exactly one judge call");
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        store::parse_judge_verdicts(&verdicts),
        vec![store::JudgeRepRecord {
            winner: Some(0),
            rung: Some("glm-5.3-flash+images".to_owned())
        }]
    );
}
