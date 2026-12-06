use axum::extract::{ConnectInfo, Path, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::get;
use axum::{Json, Router};
use serde::{Deserialize, Serialize};
use std::net::SocketAddr;

use crate::ratelimit::Rejection;
use crate::snapshot;
use crate::web::{client_ip, SharedState};

/// R2-3#5: briefs are bounded so a runaway client cannot submit unbounded
/// payloads; the cap is shared with the web form handler.
pub const MAX_BRIEF_CHARS: usize = 4000;

/// Decision 9: the lane-count dropdown's explicit range — validated here so
/// BOTH entry points (the JSON API and the dialog confirm) share one rule:
/// `auto` (absent) or exactly 1..=8 (one worker per parallel agent, the
/// decomposition hard cap).
pub fn validate_lane_count(n: usize) -> Result<(), String> {
    if (1..=crate::web::MAX_WORKERS).contains(&n) {
        Ok(())
    } else {
        Err(format!(
            "lane_count must be in range 1..={}",
            crate::web::MAX_WORKERS
        ))
    }
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/api/runs", get(list_runs).post(create_run))
        .route("/api/runs/{run_id}", get(get_run))
        .route("/runs/{run_id}", get(get_run))
        .route("/healthz", get(healthz))
        .with_state(state)
}

#[derive(Debug, Deserialize)]
pub struct CreateRunBody {
    pub brief: String,
    /// Decision 9: the explicit lane count (None = `auto` — the decomposition
    /// agent decides). An explicit value is validated 1..=8 here and passed
    /// to the split agent as an "exactly N lanes" constraint.
    #[serde(default)]
    pub n_lanes: Option<usize>,
    /// Squadron Lab: the web project on disk this run iterates on (absolute
    /// path to an existing folder). Every lane gets its own copy. Optional
    /// for now — lanes without a target start from an empty folder copy.
    #[serde(default)]
    pub target_dir: Option<String>,
}

#[derive(Debug, Serialize)]
pub struct CreateRunResponse {
    pub run_id: String,
    pub status: String,
    pub n_lanes: i64,
}

// Axum handlers return the full Response type; the variant size is inherent
// to the framework, not a design issue worth boxing at this call site.
#[allow(clippy::result_large_err)]
async fn create_run(
    State(state): State<SharedState>,
    headers: HeaderMap,
    ConnectInfo(info): ConnectInfo<SocketAddr>,
    Json(body): Json<CreateRunBody>,
) -> Result<(StatusCode, Json<CreateRunResponse>), axum::response::Response> {
    // R2-3#5: validation failures are client errors (400 + JSON), not 500.
    // Audit R3 finding: web-form parity — an empty or whitespace-only brief is
    // a 400, not a run (brief is DATA; only whitespace normalization happens).
    let brief = body.brief.trim().to_owned();
    if brief.is_empty() {
        return Err(bad_request("brief must not be empty").into_response());
    }
    if brief.chars().count() > MAX_BRIEF_CHARS {
        return Err(
            bad_request(&format!("brief exceeds {MAX_BRIEF_CHARS} characters")).into_response(),
        );
    }
    // Decision 9: an explicit lane count is validated here (the dropdown's
    // 1–8 range) and drives the split agent as an "exactly N lanes"
    // constraint; absent = auto (the decomposition decides).
    if let Some(n) = body.n_lanes {
        if let Err(e) = validate_lane_count(n) {
            return Err(bad_request(&e).into_response());
        }
    }
    // Squadron Lab: the target folder must exist and be a directory when
    // given (it is copied per lane before any agent runs).
    let target_dir = match body.target_dir.as_deref() {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let path = std::path::PathBuf::from(raw.trim());
            if !path.is_absolute() {
                return Err(bad_request("target_dir must be absolute").into_response());
            }
            if !path.is_dir() {
                return Err(bad_request("target_dir must be an existing directory").into_response());
            }
            Some(path)
        }
    };
    // Review F3 #1/#2: bounded anonymous run creation (CSRF does not apply to
    // the JSON API; the rate limits do).
    let ip = client_ip(&headers, ConnectInfo(info));
    if let Err(rejection) = state.limiter.check(&ip, &state.store).await {
        return Err(rejected(&rejection));
    }
    let run = match body.n_lanes {
        Some(n) => {
            // Explicit path: the cases are planned HERE (decomposition with
            // the exact-count constraint, template fallback without a
            // machine LLM), then the same case-driven execution machinery as
            // the dialog confirm runs them. The stored brief stays the
            // user's own text — the constraint rides only in the split
            // agent's prompt data.
            let cases = explicit_cases(&state, &brief, n).await;
            state
                .start_pipeline_cases(brief, cases, target_dir)
                .await
                .map_err(internal_json)?
        }
        None => {
            let n = state.config.n_lanes;
            if let Err(e) = orchestrator::PipelineConfig::validate_n(n) {
                return Err(bad_request(&e).into_response());
            }
            state
                .start_pipeline(brief, n, state.real_harness(), target_dir)
                .await
                .map_err(internal_json)?
        }
    };
    state.limiter.record(&ip, &run.id);
    Ok((
        StatusCode::CREATED,
        Json(CreateRunResponse {
            run_id: run.id.clone(),
            status: run.status,
            n_lanes: run.n_lanes,
        }),
    ))
}

/// Decision 9: the explicit-count case planning for the JSON API. The
/// decomposition runs with the "exactly N lanes" constraint in the brief
/// data; its output is normalized to exactly N (truncate over-production,
/// top up from the template angles), and without a machine LLM the
/// deterministic template fallback produces all N cases.
async fn explicit_cases(state: &SharedState, brief: &str, n: usize) -> Vec<serde_json::Value> {
    let session = format!("api-{}", uuid::Uuid::new_v4().simple());
    let cases = match state.machine_llm().await {
        Some(llm) => {
            let constrained = crate::web::constrained_brief(brief, Some(n));
            orchestrator::decompose_brief(
                &llm,
                &session,
                &constrained,
                &state.effective_config().await.impl_model,
            )
            .await
            .cases
        }
        None => Vec::new(),
    };
    crate::web::normalize_case_count(cases, brief, n)
}

fn internal_json(e: String) -> axum::response::Response {
    (
        StatusCode::INTERNAL_SERVER_ERROR,
        Json(serde_json::json!({ "error": e })),
    )
        .into_response()
}

async fn list_runs(
    State(state): State<SharedState>,
) -> Result<Json<Vec<store::Run>>, (StatusCode, String)> {
    state.store.list_runs().await.map(Json).map_err(internal)
}

async fn get_run(
    State(state): State<SharedState>,
    Path(run_id): Path<String>,
) -> Result<Json<snapshot::Snapshot>, (StatusCode, String)> {
    // R2-3#3: every {run_id} extractor is gated through the shared helper.
    if !crate::web::valid_id(&run_id) {
        return Err((StatusCode::NOT_FOUND, "run not found".to_owned()));
    }
    snapshot::build_snapshot(&state.store, &run_id)
        .await
        .map(Json)
        .ok_or_else(|| (StatusCode::NOT_FOUND, "run not found".to_owned()))
}

async fn healthz() -> &'static str {
    "ok"
}

fn bad_request(msg: &str) -> (StatusCode, Json<serde_json::Value>) {
    (
        StatusCode::BAD_REQUEST,
        Json(serde_json::json!({ "error": msg })),
    )
}

/// Review F3: 429 + Retry-After when a rate limit refuses the creation.
fn rejected(rejection: &Rejection) -> axum::response::Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(axum::http::header::RETRY_AFTER, "60")],
        Json(serde_json::json!({ "error": rejection.message() })),
    )
        .into_response()
}

fn internal<E: std::fmt::Display>(e: E) -> (StatusCode, String) {
    (StatusCode::INTERNAL_SERVER_ERROR, e.to_string())
}
