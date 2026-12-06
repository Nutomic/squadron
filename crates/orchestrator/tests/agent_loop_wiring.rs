#![allow(clippy::unwrap_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

//! Step-3 wiring, end to end on the REAL agent path (`HarnessMode::Real`):
//! the implementer phase runs the `agent_loop` dispatch loop (tool calls:
//! write_file, run_cmd, finish), the validator phase addresses the lane's
//! LOCAL site (127.0.0.1:<port> — the detached server the implementer
//! started), captures a screenshot through the bare system Chromium (capture
//! crate, binary from `SQUADRON_CHROMIUM`), and the judge consensus picks a
//! winner from mixed-model reps. Transcripts land next to the lane's
//! artifacts as evidence.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::{Json as AxumJson, State};
use axum::http::StatusCode;
use axum::routing::post;
use axum::{Json, Router};
use orchestrator::{
    HarnessMode, HubRegistry, PipelineConfig, PipelineCtx, RunRequest, ScreenshotQueue,
    SlotSemaphore, SseHub,
};
use serde_json::{json, Value};
use store::Store;

mod common;

static ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

#[derive(Default)]
struct StubState {
    bodies: std::sync::Mutex<Vec<Value>>,
}

fn cases_json() -> String {
    json!({"cases": [
        {"label": "case-0", "impl_prompt": "Build case 0: a small page."},
        {"label": "case-1", "impl_prompt": "Build case 1: a small page."}
    ]})
    .to_string()
}

fn impl_tool_call(id: &str, name: &str, args: Value) -> Value {
    json!({
        "id": id,
        "type": "function",
        "function": {"name": name, "arguments": args.to_string()}
    })
}

fn assistant_tools(tool_calls: Vec<Value>) -> Value {
    json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": null, "tool_calls": tool_calls}, "finish_reason": "tool_calls"}],
        "usage": {"opencode": {"allowance": {"usd": 0.01}}}
    })
}

fn assistant_text(content: Value) -> Value {
    json!({
        "choices": [{"index": 0, "message": {"role": "assistant", "content": content}, "finish_reason": "stop"}],
        "usage": {"opencode": {"allowance": {"usd": 0.02}}}
    })
}

/// The canned `finish` summary: the implementer's schema-JSON answer (the
/// gate parses the LAST JSON object out of the loop's final text).
fn impl_summary(port: u16) -> Value {
    json!({
        "summary": "Wrote the page and started the detached local server.",
        "files": 2,
        "run_command": format!("python3 -m http.server {port} --bind 127.0.0.1"),
        "done": true,
        "blockers": []
    })
}

fn val_summary() -> Value {
    json!({
        "verdict": "pass",
        "features": ["the lane site answers 200 on loopback", "screenshot captured"],
        "bugs": [],
        "security": [],
        "quality_score": 85.0,
        "summary": "Detailed validation: the local site serves the built page; code excerpts match the claims."
    })
}

fn judge_json() -> Value {
    json!({
        "ranking": [0, 1],
        "winner": 0,
        "verdict_card": "Lane 0 wins. Well built.",
        "reasons": ["stub judge picked the first lane"],
        "case_fulfillment": {"state": "unverifiable", "evidence": "stub judge has no real evidence"}
    })
}

/// A fake chromium: writes the PNG magic + filler to the `--screenshot=` arg
/// and records its args (asserted below). The shebang must be the FIRST
/// bytes of the file.
const FAKE_CHROMIUM: &str = r#"#!/bin/sh
out=''
for arg in "$@"; do case "$arg" in --screenshot=*) out="${arg#--screenshot=}";; esac; done
printf '%s\n' "$@" > "$out.args"
{ printf '\211PNG\015\012\032\012'; head -c 64 /dev/zero; } > "$out"
"#;

fn stub_router(state: Arc<StubState>, site_port: u16, data_dir: PathBuf) -> Router {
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
                if system.starts_with("Role: brief decomposer") {
                    return (
                        StatusCode::OK,
                        Json(assistant_text(Value::String(cases_json()))),
                    );
                }
                if system.starts_with("Role: validator") {
                    // The validator answers in one turn, plain text (no tool
                    // calls): the loop completes and the pipeline gates the
                    // schema-JSON answer.
                    return (
                        StatusCode::OK,
                        Json(assistant_text(Value::String(val_summary().to_string()))),
                    );
                }
                if system.starts_with("Role: judge") {
                    return (
                        StatusCode::OK,
                        Json(assistant_text(Value::String(judge_json().to_string()))),
                    );
                }
                // Implementer/revision script. The lane comes from the case
                // prompt in the user turn; the on-disk page decides the
                // phase — stateless across retries and self-heal re-runs.
                let user = body["messages"]
                    .as_array()
                    .and_then(|msgs| msgs.get(1))
                    .and_then(|m| m["content"].as_str())
                    .unwrap_or_default();
                let lane = if user.contains("case 1") { 1 } else { 0 };
                let page = lane_page_written(&data_dir, lane);
                let reply = if page {
                    assistant_text(Value::String(impl_summary(site_port).to_string()))
                } else {
                    assistant_tools(vec![
                        impl_tool_call(
                            "call_1",
                            "write_file",
                            json!({"path": "index.html", "content": "<h1>lane site</h1>\n"}),
                        ),
                        impl_tool_call(
                            "call_2",
                            "run_cmd",
                            json!({"command": format!(
                                "nohup python3 -m http.server {site_port} --bind 127.0.0.1 > server.log 2>&1 & sleep 0.3"
                            )}),
                        ),
                    ])
                };
                (StatusCode::OK, Json(reply))
            }),
        )
        .with_state(state)
}

/// Has the implementer agent's write_file tool produced the lane page yet?
/// Scans `data_dir/runs/<run>/lanes/<lane>/index.html` (the run id is not
/// known to the stub).
fn lane_page_written(data_dir: &std::path::Path, lane: u32) -> bool {
    let Ok(runs) = std::fs::read_dir(data_dir.join("runs")) else {
        return false;
    };
    runs.flatten().any(|run| {
        data_dir
            .join("runs")
            .join(run.file_name())
            .join("lanes")
            .join(lane.to_string())
            .join("index.html")
            .is_file()
    })
}

async fn spawn_stub(port: u16, data_dir: PathBuf) -> (String, Arc<StubState>) {
    let state = Arc::new(StubState::default());
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let addr = listener.local_addr().unwrap();
    let served = state.clone();
    tokio::spawn(async move {
        let _ = axum::serve(listener, stub_router(served, port, data_dir)).await;
    });
    (format!("http://{addr}/chat/completions"), state)
}

fn chat_calls(state: &StubState) -> Vec<Value> {
    state
        .bodies
        .lock()
        .unwrap()
        .iter()
        .filter(|body| {
            let system = body["messages"][0]["content"].as_str().unwrap_or_default();
            !(system.contains("brief decomposer") || system.contains("judge"))
        })
        .cloned()
        .collect()
}

async fn wait_run(store: &Store, run_id: &str) -> store::Run {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(common::wait_secs());
    loop {
        let run = store.get_run(run_id).await.unwrap().unwrap();
        if run.status == "judged" || run.status == "partial" || run.status == "failed" {
            return run;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "run {run_id} did not finish"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The REAL agent path end to end: tool-calling implementer, live local-site
/// validation with a captured screenshot, mixed-model judge consensus.
#[tokio::test(flavor = "multi_thread")]
async fn real_agent_loop_runs_implementer_validator_and_consensus_locally() {
    let _env = ENV_LOCK.lock().await;
    let dir = tempfile::tempdir().unwrap();

    // One detached lane server for both lanes (the loser's bind fails; the
    // winner's server answers the validator's loopback probes for both).
    let site_listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let site_port = site_listener.local_addr().unwrap().port();
    drop(site_listener);

    // Fake chromium for the validator capture (binary from the env).
    let chromium = dir.path().join("fake-chromium");
    std::fs::write(&chromium, FAKE_CHROMIUM).unwrap();
    {
        use std::os::unix::fs::PermissionsExt;
        let mut perms = std::fs::metadata(&chromium).unwrap().permissions();
        perms.set_mode(0o755);
        std::fs::set_permissions(&chromium, perms).unwrap();
    }
    std::env::set_var("SQUADRON_CHROMIUM", &chromium);

    let data_dir = dir.path().join("data");
    let (endpoint, stub) = spawn_stub(site_port, data_dir.clone()).await;

    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();

    let config = PipelineConfig {
        n_lanes: 2,
        max_running_slots: 10,
        test_mode: true,
        data_dir: dir.path().join("data"),
        impl_deadline: Duration::from_secs(60),
        val_deadline: Duration::from_secs(60),
        judge_deadline: Duration::from_secs(30),
        judge_models: vec!["m-a".to_owned(), "m-b".to_owned()],
        ..PipelineConfig::default()
    };
    std::fs::create_dir_all(&config.data_dir).unwrap();
    let screenshots = ScreenshotQueue::with_data_dir(store.clone(), true, config.data_dir.clone());
    let slots = SlotSemaphore::new(config.max_running_slots);
    let hub_registry: HubRegistry = Arc::new(tokio::sync::RwLock::new(HashMap::new()));
    let ctx = Arc::new(PipelineCtx {
        store: store.clone(),
        machine_llm: Some(Arc::new(llm_gateway::MachineLlmClient::new(
            "test-key", &endpoint,
        ))),
        sse: SseHub::new(256),
        screenshots,
        config,
        slots,
        hub_registry: Some(hub_registry.clone()),
        lane_queue: None,
    });

    let run = orchestrator::start_run(
        ctx.clone(),
        RunRequest {
            brief: "Build a small lane page".to_owned(),
            n_lanes: 2,
            harness: HarnessMode::Real,
            target_dir: None,
        },
    )
    .await
    .unwrap();

    let final_run = wait_run(&store, &run.id).await;
    assert_eq!(
        final_run.status,
        "judged",
        "verdict={:?} lanes={:?}",
        final_run.judge_verdict,
        store
            .list_lanes(&run.id)
            .await
            .unwrap()
            .iter()
            .map(|l| (l.idx, l.state.clone(), l.error.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(final_run.winner_lane, Some(0));
    assert_eq!(
        final_run.judge_verdict.as_deref(),
        Some("Lane 0 wins. Well built.")
    );
    // Judge consensus: one rep per model, model names in the verdict JSON.
    let verdicts = store
        .get_run_judge_verdicts(&run.id)
        .await
        .unwrap()
        .unwrap_or_default();
    let parsed: Vec<Value> = serde_json::from_str(&verdicts).unwrap();
    assert_eq!(parsed.len(), 2, "one rep per judge model: {verdicts}");
    assert_eq!(parsed[0]["model"], json!("m-a"));
    assert_eq!(parsed[1]["model"], json!("m-b"));

    for lane in store.list_lanes(&run.id).await.unwrap() {
        assert_eq!(lane.state, "validated", "lane {:?}", lane.error);
        assert_eq!(lane.val_verdict.as_deref(), Some("pass"));
        // The lane folder holds the page the implementer agent WROTE via its
        // write_file tool call.
        let lane_dir = PathBuf::from(lane.local_path.clone().unwrap());
        assert!(
            lane_dir.join("index.html").is_file(),
            "the agent loop wrote index.html into the lane copy"
        );
        assert_eq!(
            std::fs::read_to_string(lane_dir.join("index.html")).unwrap(),
            "<h1>lane site</h1>\n",
            "the write_file tool wrote the exact content"
        );
        // Transcripts persisted next to the lane's artifacts (agent loop
        // evidence).
        let artifacts = dir
            .path()
            .join("data")
            .join("runs")
            .join(&run.id)
            .join(format!("lane-{}", lane.idx));
        for role in ["implementer", "validator"] {
            let transcript = artifacts.join(format!("transcript-{role}.json"));
            assert!(transcript.is_file(), "transcript-{role}.json persisted");
            let steps: Vec<Value> =
                serde_json::from_str(&std::fs::read_to_string(&transcript).unwrap()).unwrap();
            assert!(
                !steps.is_empty(),
                "transcript-{role} carries the per-step records"
            );
        }
        // The validator screenshot landed next to the artifacts (fake
        // chromium produced a PNG frame for the live local site).
        let shot = artifacts.join("validator.png");
        assert!(shot.is_file(), "validator screenshot captured: {:?}", lane);
        let args_file = PathBuf::from(format!("{}.args", shot.display()));
        let args = std::fs::read_to_string(&args_file).unwrap_or_default();
        assert!(
            args.contains(&format!("http://127.0.0.1:{site_port}/")),
            "the capture targeted the lane's local site: {args}"
        );
        // The validator's evidence referenced the live local URL.
        let report: prompts::ValidatorOutput =
            serde_json::from_str(lane.val_report_json.as_deref().unwrap()).unwrap();
        assert_eq!(report.verdict, prompts::Verdict::Pass);
    }

    // The stub saw the implementer's full tool script and the validator turn.
    let calls = chat_calls(&stub);
    assert!(
        calls.iter().any(|c| c["messages"][0]["content"]
            .as_str()
            .unwrap_or_default()
            .contains("Role: validator")),
        "a validator turn ran through the agent seam"
    );

    // Cleanup: the implementer's detached server is a real process.
    let _ = tokio::process::Command::new("pkill")
        .args(["-f", &format!("http.server {site_port}")])
        .status()
        .await;
    std::env::remove_var("SQUADRON_CHROMIUM");
}
