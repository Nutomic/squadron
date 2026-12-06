#![allow(clippy::unwrap_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

//! Judge consensus regressions (replaces the same-model multi-rep judge):
//! one rep PER configured model over the same validated lane set, each rep
//! independently gates through the schema gate + injection scan, the
//! MAJORITY winner over the gated reps is the run's winner, a rep whose
//! model errors is re-run with the configured `model` and the fallback is
//! recorded in the rep's verdict entry, and the whole loop stays bounded by
//! ONE overall judge deadline.

use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Json as AxumJson, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use llm_gateway::MachineLlmClient;
use orchestrator::{HarnessMode, PipelineCtx, RunRequest};
use serde_json::{json, Value};
use store::Store;

mod common;

use common::wait_secs;

#[derive(Clone, Copy)]
enum Failure {
    /// Every judge call answers with a clean schema-valid verdict.
    Clean,
    /// The configured judge models answer with a per-model winner (see the
    /// stub state below); everything else gates clean.
    PerModelWinners,
    /// The FIRST configured judge model answers 400 for every call; the
    /// fallback (configured `model`) gates clean. Proves the fallback path.
    FirstModelAlways400,
    /// Every judge call answers 400 immediately. Proves the deterministic
    /// fallback and the empty verdicts JSON.
    All400,
    /// The first judge call answers 400 immediately; every later call never
    /// answers — the whole consensus loop must be cut by the overall judge
    /// deadline.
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

fn judge_json_for(body: &Value, winner: usize) -> Value {
    let lane_count = body.to_string().matches("lane_idx").count().max(1);
    let ranking: Vec<usize> = (0..lane_count).collect();
    json!({
        "ranking": ranking,
        "winner": winner,
        "verdict_card": format!("Lane {winner} wins. Well built."),
        "reasons": ["stub judge picked its lane"],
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
                    Failure::Clean | Failure::PerModelWinners => false,
                    Failure::FirstModelAlways400 => model == "m-a",
                    Failure::All400 => true,
                    Failure::FirstFastThenHang => judge_call_n == 1,
                };
                if matches!(failure, Failure::FirstFastThenHang) && !reject {
                    // Never answer: the per-attempt timeout (and the overall
                    // consensus deadline under test) must cut it off.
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
                let winner = match failure {
                    // m-a votes lane 0; m-b and m-c vote lane 1.
                    Failure::PerModelWinners => {
                        if model == "m-a" {
                            0
                        } else {
                            1
                        }
                    }
                    _ => 0,
                };
                (
                    StatusCode::OK,
                    Json(json!({
                        "choices": [{"index": 0, "message": {"role": "assistant", "content": judge_json_for(&body, winner).to_string()}, "finish_reason": "stop"}],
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

async fn test_ctx(
    dir: &std::path::Path,
    endpoint: &str,
    judge_models: Vec<&str>,
) -> Arc<PipelineCtx> {
    let ctx = common::test_ctx(dir, 2, 0, wait_secs(), wait_secs()).await;
    Arc::new(PipelineCtx {
        machine_llm: Some(Arc::new(MachineLlmClient::new("test-key", endpoint))),
        config: orchestrator::PipelineConfig {
            judge_models: judge_models.into_iter().map(str::to_owned).collect(),
            ..ctx.config.clone()
        },
        ..(*ctx).clone()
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
            target_dir: None,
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

/// Every configured model gets exactly one rep; each gated rep's verdict
/// entry carries its model name; the MAJORITY winner is the run's winner and
/// the operative verdict is the first rep that picked it.
#[tokio::test(flavor = "multi_thread")]
async fn majority_winner_wins_and_each_rep_carries_its_model() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, stub) = spawn_stub(Failure::PerModelWinners).await;
    let ctx = test_ctx(dir.path(), &endpoint, vec!["m-a", "m-b", "m-c"]).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    assert_eq!(
        final_run.winner_lane,
        Some(1),
        "m-b and m-c vote lane 1: the majority winner is lane 1"
    );
    // One judge call per rep (all images rung, single attempt each).
    let calls = judge_calls(&stub);
    assert_eq!(calls.len(), 3, "one rep per configured model: {calls:?}");
    assert_eq!(
        calls
            .iter()
            .map(|b| b["model"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        vec!["m-a", "m-b", "m-c"],
        "reps run in model-list order"
    );
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        serde_json::from_str::<Value>(&verdicts).unwrap(),
        json!([
            {"winner": 0, "rung": "primary+images", "model": "m-a"},
            {"winner": 1, "rung": "primary+images", "model": "m-b"},
            {"winner": 1, "rung": "primary+images", "model": "m-c"}
        ]),
        "per-rep model names travel in runs.judge_verdicts_json: {verdicts}"
    );
    assert_eq!(
        store::judge_agreement_label(&verdicts, Some(1)),
        "2/3",
        "2 of 3 reps agree with the majority winner"
    );
    assert_eq!(
        final_run.judge_verdict.as_deref(),
        Some("Lane 1 wins. Well built."),
        "the operative verdict is the first rep that picked the majority winner"
    );
    assert_rung(&store, &final_run, "primary+images").await;
}

/// A rep whose model errors is re-run with the configured `model` and the
/// fallback is recorded in the rep's verdict entry.
#[tokio::test(flavor = "multi_thread")]
async fn rep_model_error_falls_back_to_the_configured_model() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, stub) = spawn_stub(Failure::FirstModelAlways400).await;
    let ctx = test_ctx(dir.path(), &endpoint, vec!["m-a"]).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    assert_eq!(final_run.winner_lane, Some(0));
    let calls = judge_calls(&stub);
    assert_eq!(
        calls.len(),
        3,
        "rep m-a burns both ladder rungs (400s); the fallback rep gates on its image rung: {calls:?}"
    );
    assert_eq!(calls[0]["model"], json!("m-a"));
    assert_eq!(calls[1]["model"], json!("m-a"));
    assert_eq!(
        calls[2]["model"],
        json!(llm_gateway::IMPLEMENTER_MODEL),
        "the fallback re-run uses the configured `model`"
    );
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(
        serde_json::from_str::<Value>(&verdicts).unwrap(),
        json!([
            {
                "winner": 0,
                "rung": "primary+images",
                "model": "m-a",
                "fallback_to": llm_gateway::IMPLEMENTER_MODEL
            }
        ]),
        "the fallback is recorded in the rep's verdict entry: {verdicts}"
    );
}

/// A rep already ON the fallback model gets no pointless re-run: two 400ing
/// rungs and the rep simply does not count.
#[tokio::test(flavor = "multi_thread")]
async fn rep_on_the_fallback_model_is_not_rerun() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, stub) = spawn_stub(Failure::All400).await;
    // Every rung 400s for the rep, and the rep IS the fallback model: no
    // pointless re-run, the rep simply does not count.
    let ctx = test_ctx(dir.path(), &endpoint, vec![llm_gateway::IMPLEMENTER_MODEL]).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    let calls = judge_calls(&stub);
    assert_eq!(
        calls.len(),
        2,
        "no fallback re-run for a rep already on the fallback model: {calls:?}"
    );
    assert_eq!(
        final_run.status, "judged",
        "no gated rep -> deterministic fallback verdict"
    );
    assert_rung(&store, &final_run, "deterministic_fallback").await;
    let verdicts = store
        .get_run_judge_verdicts(&final_run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(verdicts, "[]", "no rep gated -> no verdict entries");
}

/// F38: the whole consensus loop is bounded by ONE overall judge deadline.
/// Rep 0's first call answers 400 fast; every later call never answers. The
/// per-attempt ladder timeout and the overall deadline cut the loop — the
/// run still terminalizes with the deterministic verdict.
#[tokio::test(flavor = "multi_thread")]
async fn overall_deadline_bounds_the_consensus_loop() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, _stub) = spawn_stub(Failure::FirstFastThenHang).await;
    let mut ctx = test_ctx(
        dir.path(),
        &endpoint,
        vec!["m-a", "m-b", llm_gateway::IMPLEMENTER_MODEL],
    )
    .await;
    Arc::get_mut(&mut ctx).unwrap().config.judge_deadline = Duration::from_secs(3);
    let store = ctx.store.clone();
    let started = std::time::Instant::now();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;
    let elapsed = started.elapsed();

    assert!(
        elapsed < Duration::from_secs(4),
        "the consensus loop must fit in ONE judge deadline (+ settle margin), took {elapsed:?}"
    );
    assert_eq!(final_run.status, "judged");
    assert_rung(&store, &final_run, "deterministic_fallback").await;
    assert_eq!(
        final_run.judge_verdict.as_deref(),
        Some("Winner selected by fallback. Criteria met."),
        "overall timeout degrades exactly like the judge-timeout path"
    );
    let verdicts = store
        .get_run_judge_verdicts(&final_run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(verdicts, "[]", "no rep gated -> no verdict entries");
}

/// Every judge call 400ing still terminalizes the run with the
/// deterministic verdict and an empty verdicts JSON (no judge error may
/// escape to the run-level failure handler).
#[tokio::test(flavor = "multi_thread")]
async fn all_reps_400_yields_deterministic_fallback() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, stub) = spawn_stub(Failure::All400).await;
    let ctx = test_ctx(dir.path(), &endpoint, vec!["m-a", "m-b"]).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    assert_eq!(
        final_run.judge_verdict.as_deref(),
        Some("Winner selected by fallback. Criteria met.")
    );
    assert_eq!(
        judge_calls(&stub).len(),
        8,
        "each rep burns both rungs, each non-fallback-model rep adds a fallback ladder: {calls}",
        calls = judge_calls(&stub).len()
    );
    assert_rung(&store, &final_run, "deterministic_fallback").await;
    let verdicts = store
        .get_run_judge_verdicts(&final_run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    assert_eq!(verdicts, "[]");
}

/// An empty configured judge_models falls back to the default consensus
/// models (two known flash variants here: the validator and implementer
/// defaults), each rep carrying its model name.
#[tokio::test(flavor = "multi_thread")]
async fn empty_judge_models_uses_the_default_consensus_list() {
    let dir = tempfile::tempdir().unwrap();
    let (endpoint, stub) = spawn_stub(Failure::Clean).await;
    let ctx = test_ctx(dir.path(), &endpoint, vec![]).await;
    let store = ctx.store.clone();
    let run = start(ctx).await;
    let final_run = wait_run(&store, &run.id).await;

    assert_eq!(final_run.status, "judged");
    let calls = judge_calls(&stub);
    assert_eq!(
        calls
            .iter()
            .map(|b| b["model"].as_str().unwrap_or_default().to_owned())
            .collect::<Vec<_>>(),
        vec![
            llm_gateway::VALIDATOR_MODEL.to_owned(),
            llm_gateway::IMPLEMENTER_MODEL.to_owned()
        ],
        "the default consensus list runs one rep per default model"
    );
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
                rung: Some("primary+images".to_owned())
            },
            store::JudgeRepRecord {
                winner: Some(0),
                rung: Some("primary+images".to_owned())
            },
        ]
    );
    assert_eq!(
        store::judge_agreement_label(&verdicts, Some(0)),
        "2/2",
        "both default reps agree with the majority winner"
    );
}
