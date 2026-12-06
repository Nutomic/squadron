use askama::Template;
use axum::body::Body;
use axum::extract::{ConnectInfo, Json, Path, Query, Request, State};
use axum::http::{header, HeaderMap, Method, StatusCode};
use axum::response::{Html as HtmlResponse, IntoResponse, Response};
use axum::routing::{get, post};
use axum::Router;
use chrono::{TimeZone, Utc};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, OnceLock};
use store::{Lane, Run, Store};

use crate::csrf;
use crate::lifecycle::LaneKey;
use crate::ratelimit::Rejection;
use crate::state::AppState;

/// Wave C: the dialog owns the lane count — one worker per parallel agent,
/// hard cap shared with the decomposition phase (MAX_DECOMPOSE_CASES = 8).
/// Decision 9: the dropdown's explicit 1–8 range is bounded by the same cap.
pub const MAX_WORKERS: usize = orchestrator::MAX_DECOMPOSE_CASES;
/// Case prompts are DATA: a decomposed impl_prompt is the brief plus the
/// case's angle (the boilerplate constraints ride along at execution time, see
/// `prompts::impl_prompt_with_constraints`), so a multiple of the brief cap
/// bounds the payload without rejecting realistic decompositions.
pub const MAX_CASE_PROMPT_CHARS: usize = crate::api::MAX_BRIEF_CHARS * 4;
const MAX_LABEL_CHARS: usize = 200;
/// The proxy forwards request bodies up to this cap (a dev-server POST).
const MAX_PROXY_BODY_BYTES: usize = 2 * 1024 * 1024;

pub type SharedState = Arc<AppState>;

/// Wave C/R2 finding 6: a run cannot change once it reaches one of these
/// statuses. `partial` (F27: some lanes validated, some failed) is terminal
/// too — the winner among the surviving lanes is already chosen.
fn is_terminal_status(status: &str) -> bool {
    matches!(status, "judged" | "partial" | "failed" | "promoted")
}

pub fn router(state: SharedState) -> Router {
    Router::new()
        .route("/", get(index))
        .route(
            "/settings",
            get(crate::settings::settings_page).post(crate::settings::save_settings),
        )
        .route("/settings/test", post(crate::settings::test_connection))
        // Decision 9: the runs card grid (newest → oldest, chain children to
        // the RIGHT of their parent). The home page polls this fragment every
        // 5s (htmx polling only, decision 11 — no SSE).
        // Track D: cross-run quality leaderboard, grouped by agent count.
        .route("/leaderboard", get(leaderboard_page))
        .route("/runs/cards", get(runs_cards))
        .route("/api/preview", post(preview))
        .route("/runs", post(confirm))
        .route("/runs/seed", post(seed_run))
        // Decision 7: the lanes view (run page) — the poll doubles as the
        // lifecycle TTL heartbeat for the run's lane servers.
        .route("/{run_id}", get(lanes_page))
        .route("/{run_id}/lanes", get(lanes_fragment))
        .route("/{run_id}/lane/{idx}", get(lane_detail))
        .route("/{run_id}/thumb/{idx}", get(thumb))
        .route("/{run_id}/source/{idx}", get(source))
        // Decision 7: the lane proxy — UI links route through
        // /lane/{run_id}/{idx}/... so they survive restarts (the port can
        // change between starts; the path never does). The bare and
        // trailing-slash forms are separate routes: the {*rest} wildcard
        // needs at least one character, but the iframe/links carry the
        // trailing slash so the lane site's OWN relative URLs resolve under
        // the prefix.
        .route(
            "/lane/{run_id}/{idx}",
            get(lane_proxy_root).post(lane_proxy_root),
        )
        .route(
            "/lane/{run_id}/{idx}/",
            get(lane_proxy_root).post(lane_proxy_root),
        )
        .route(
            "/lane/{run_id}/{idx}/{*rest}",
            get(lane_proxy_rest).post(lane_proxy_rest),
        )
        .route("/robots.txt", get(robots_txt))
        .route("/static/{*path}", get(serve_static))
        .with_state(state)
}

#[derive(Template)]
#[template(path = "index.html")]
pub struct IndexTemplate {
    /// Decision 9: the lane-count dropdown next to the prompt input —
    /// `auto` (decomposition decides) plus explicit 1–8.
    pub lane_counts: Vec<LaneCountOption>,
    /// Review F3 #3: double-submit CSRF token, also set as a cookie.
    pub csrf_token: String,
    /// Decision 6: seeded continuation (empty strings/-1 = fresh run).
    pub seed_run_id: String,
    pub seed_lane_idx: i64,
    pub seed_prompt: String,
}

/// One lane-count dropdown option: `auto` first (rendered statically in the
/// template), then the explicit 1–8 options (value + label).
pub struct LaneCountOption {
    pub value: usize,
    pub label: String,
}

/// UI decision 12: first start (no `base_url` in the SQLite config) — the
/// home page shows the settings panel instead of the launch form; afterwards
/// the gear button in the header reopens the panel.
async fn index(
    State(state): State<SharedState>,
    Query(query): Query<HashMap<String, String>>,
) -> Response {
    if !crate::settings::has_endpoint(&state.store).await {
        return crate::settings::first_start_page(&state).await;
    }
    // Decision 6: /?continue=<run_id>:<lane_idx> — a manually kept lane seeds
    // the NEXT run. The home page prefills the prompt (editable) and carries
    // the seed context through preview → confirm; the launched run is
    // chained (base_run_id/chain_id) and starts from the lane's folder copy.
    let seed = query
        .get("continue")
        .and_then(|raw| raw.split_once(':'))
        .filter(|(run_id, lane)| valid_id(run_id) && !lane.is_empty())
        .and_then(|(run_id, lane_idx)| {
            let lane_idx = lane_idx.parse::<i64>().ok()?;
            Some((run_id.to_owned(), lane_idx))
        });
    let (seed_run_id, seed_lane_idx, seed_prompt) = match &seed {
        Some((run_id, lane_idx)) => {
            let prompt = match get_run(&state, run_id).await {
                Some(parent) => parent.brief,
                None => String::new(),
            };
            (run_id.clone(), *lane_idx, prompt)
        }
        None => (String::new(), -1, String::new()),
    };
    let token = csrf::new_token();
    let tpl = IndexTemplate {
        lane_counts: (1..=MAX_WORKERS)
            .map(|n| LaneCountOption {
                value: n,
                label: if n == 1 {
                    "1 lane".to_owned()
                } else {
                    format!("{n} lanes")
                },
            })
            .collect(),
        csrf_token: token.clone(),
        seed_run_id,
        seed_lane_idx,
        seed_prompt,
    };
    let mut res = HtmlResponse(tpl.render().unwrap_or_default()).into_response();
    let (name, value) = csrf::set_cookie_header(&token);
    res.headers_mut().insert(name, value);
    res
}

#[derive(Deserialize)]
pub struct PreviewBody {
    pub brief: Option<String>,
    /// Decision 9: the dropdown's explicit lane count (None = `auto` — the
    /// decomposition agent decides). Validated here (shared with api.rs) and
    /// passed to the split agent as an "exactly N lanes" constraint.
    pub lane_count: Option<usize>,
    /// Review F3 #3: double-submit token (must match the squadron_csrf cookie).
    pub csrf_token: Option<String>,
}

#[derive(Deserialize, Clone)]
pub struct ConfirmBody {
    /// Display brief for the runs table; when absent the first case prompt
    /// stands in (the dialog usually sends the typed brief).
    pub brief: Option<String>,
    /// The edited cases from the prompt-editing dialog — one worker per
    /// parallel agent. This is the ONLY persistence input: no decomposition
    /// happens at confirm time.
    #[serde(default)]
    pub cases: Vec<CaseInput>,
    /// Decision 9: the explicit lane count the run was planned for (None =
    /// auto). When present, the submitted cases must be exactly N — the
    /// explicit dropdown is an exact lane count, not a hint.
    pub lane_count: Option<usize>,
    /// Decision 6: seeded continuation — the run this one continues from
    /// (base_run_id) and the kept lane index. When present the submitted
    /// brief drives ONE lane starting from the kept lane's folder copy.
    pub seed_run_id: Option<String>,
    pub seed_lane_idx: Option<i64>,
    /// Squadron Lab: the web project on disk this run iterates on (absolute
    /// path to an existing folder). Every lane gets its own copy.
    pub target_dir: Option<String>,
    /// Review F3 #3: double-submit token (must match the squadron_csrf cookie).
    pub csrf_token: Option<String>,
}

#[derive(Deserialize, Clone, Serialize)]
pub struct CaseInput {
    pub label: Option<String>,
    pub impl_prompt: String,
}

/// Wave C #1: stateless preview. Runs the SAME decomposition call the
/// pipeline uses (`orchestrator::decompose_brief`: same retry-on-empty and
/// guaranteed single-raw-brief fallback), gated + injection-scanned like all
/// agent output. Nothing is persisted — no run row, no lanes; the cases go
/// back to the browser for editing in the dialog.
async fn preview(
    State(state): State<SharedState>,
    headers: HeaderMap,
    Json(body): Json<PreviewBody>,
) -> Response {
    // CSRF first (fail closed) — the dialog fetch echoes the page token.
    if !csrf::check(&headers, body.csrf_token.as_deref()) {
        return (StatusCode::FORBIDDEN, "invalid or missing CSRF token").into_response();
    }
    let Some(brief) = body
        .brief
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty())
    else {
        return (StatusCode::BAD_REQUEST, "brief must not be empty").into_response();
    };
    if !valid_brief_len(&brief) {
        return (
            StatusCode::BAD_REQUEST,
            format!(
                "brief must be at most {} characters",
                crate::api::MAX_BRIEF_CHARS
            ),
        )
            .into_response();
    }
    // Decision 9: an explicit count is validated exactly like the JSON API
    // validates it, then becomes the split agent's constraint.
    if let Some(n) = body.lane_count {
        if let Err(e) = crate::api::validate_lane_count(n) {
            return (StatusCode::BAD_REQUEST, e).into_response();
        }
    }
    // The session id only feeds the gateway's x-opencode-session header
    // (F12): a fresh id per preview keeps user sessions from bleeding into
    // each other; nothing with this id is persisted.
    let preview_id = format!("preview-{}", uuid::Uuid::new_v4().simple());
    let cases = match (state.machine_llm().await, body.lane_count) {
        (Some(llm), explicit) => {
            let outcome = orchestrator::decompose_brief(
                &llm,
                &preview_id,
                &constrained_brief(&brief, explicit),
                &state.effective_config().await.impl_model,
            )
            .await
            .cases;
            match explicit {
                // "exactly N lanes": normalize the decomposition to exactly N
                // (truncate over-production, top up from the template angles
                // when the model under-produced).
                Some(n) => normalize_case_count(outcome, &brief, n),
                None => outcome,
            }
        }
        (None, Some(n)) => template_cases(&brief, n),
        (None, None) => template_cases(&brief, state.config.n_lanes),
    };
    Json(json!({ "cases": cases })).into_response()
}

/// Decision 9: the brief DATA the split agent sees carries the explicit
/// constraint ("exactly N lanes") — the decomposition prompt treats a number
/// in the brief as a request for exactly that many lanes. `None` leaves the
/// brief untouched (auto mode: the agent decides). Shared with the JSON API's
/// explicit path.
pub(crate) fn constrained_brief(brief: &str, lane_count: Option<usize>) -> String {
    match lane_count {
        Some(n) => format!("{brief}\n\n(exactly {n} lanes)"),
        None => brief.to_owned(),
    }
}

/// Force a case list to exactly `n` entries: truncate over-production, top
/// up under-production from the deterministic template angles. Shared with
/// the JSON API's explicit path.
pub(crate) fn normalize_case_count(mut cases: Vec<Value>, brief: &str, n: usize) -> Vec<Value> {
    cases.truncate(n);
    if cases.len() < n {
        let fill = template_cases(brief, n - cases.len());
        cases.extend(fill);
    }
    cases
}

/// No machine LLM (dev/test): mirror the pipeline's deterministic fallback —
/// template variants of the requested lane count, reshaped into the dialog's
/// {label, impl_prompt} cases. F25: the impl_prompt carries only the brief +
/// the variant's angle/stack/tone — NO boilerplate constraints (those are
/// appended at execution time, never shown to the user). F32: the shared
/// `template_case_prompt` states the prompt exactly once, then its angle.
/// Shared with the JSON API's explicit path.
pub(crate) fn template_cases(brief: &str, n: usize) -> Vec<Value> {
    prompts::template_variants(n)
        .into_iter()
        .map(|v| {
            json!({
                "label": v.angle,
                "impl_prompt": prompts::template_case_prompt(brief, &v)
            })
        })
        .collect()
}

/// Wave C #3: the confirm button. The ONLY persistence point of the dialog
/// flow: the run row and its lanes are created from the SUBMITTED (edited)
/// cases — the lane count comes from `cases.len()`, never from a decomposition
/// at confirm time. F24: the submitted cases also DRIVE the pipeline — the
/// handler enters the same execution machinery as a decomposed run
/// (`start_run_cases`): rows are created and the lanes start immediately, or
/// the run is queued for FIFO promotion when the slots don't fit. A rows-only
/// persist here is the bug this fixes: nothing ever picked the run up, so it
/// sat `queued` forever.
async fn confirm(
    State(state): State<SharedState>,
    headers: HeaderMap,
    ConnectInfo(info): ConnectInfo<SocketAddr>,
    Json(body): Json<ConfirmBody>,
) -> Response {
    // Review F3 #3: CSRF first (fail closed), then validation, then limits.
    if !csrf::check(&headers, body.csrf_token.as_deref()) {
        return (StatusCode::FORBIDDEN, "invalid or missing CSRF token").into_response();
    }
    if body.cases.is_empty() {
        return (StatusCode::BAD_REQUEST, "at least one worker is required").into_response();
    }
    if body.cases.len() > MAX_WORKERS {
        return (
            StatusCode::BAD_REQUEST,
            format!("at most {MAX_WORKERS} workers per run"),
        )
            .into_response();
    }
    // Decision 9: an explicit count must match the submitted cases exactly —
    // "exactly N lanes" is a contract, not a hint.
    if let Some(n) = body.lane_count {
        if let Err(e) = crate::api::validate_lane_count(n) {
            return (StatusCode::BAD_REQUEST, e).into_response();
        }
        if body.cases.len() != n {
            return (
                StatusCode::BAD_REQUEST,
                format!(
                    "lane_count {} requires exactly {n} workers, got {}",
                    n,
                    body.cases.len()
                ),
            )
                .into_response();
        }
    }
    let mut cases: Vec<Value> = Vec::with_capacity(body.cases.len());
    for (i, case) in body.cases.iter().enumerate() {
        let prompt = case.impl_prompt.trim();
        if prompt.is_empty() {
            return (
                StatusCode::BAD_REQUEST,
                format!("worker {} prompt must not be empty", i + 1),
            )
                .into_response();
        }
        if prompt.chars().count() > MAX_CASE_PROMPT_CHARS {
            return (
                StatusCode::BAD_REQUEST,
                format!(
                    "worker {} prompt must be at most {} characters",
                    i + 1,
                    MAX_CASE_PROMPT_CHARS
                ),
            )
                .into_response();
        }
        let label = case
            .label
            .as_deref()
            .map(str::trim)
            .filter(|l| !l.is_empty())
            .unwrap_or("worker")
            .to_owned();
        if label.chars().count() > MAX_LABEL_CHARS {
            return (
                StatusCode::BAD_REQUEST,
                format!("worker {} label is too long", i + 1),
            )
                .into_response();
        }
        cases.push(json!({"label": label, "impl_prompt": prompt}));
    }
    // Escaping/injection scan on each submitted case: the dialog text is
    // untrusted DATA exactly like every agent output.
    let markers = prompts::injection_markers(&json!({ "cases": cases }));
    if !markers.is_empty() {
        return (
            StatusCode::BAD_REQUEST,
            format!("injection markers detected at {}", markers.join(",")),
        )
            .into_response();
    }
    let brief = body
        .brief
        .map(|b| b.trim().to_owned())
        .filter(|b| !b.is_empty())
        .unwrap_or_else(|| {
            cases[0]
                .get("impl_prompt")
                .and_then(Value::as_str)
                .unwrap_or_default()
                .to_owned()
        });
    if !valid_brief_len(&brief) {
        return (
            StatusCode::BAD_REQUEST,
            format!(
                "brief must be at most {} characters",
                crate::api::MAX_BRIEF_CHARS
            ),
        )
            .into_response();
    }
    // Review F3 #1/#2: per-IP and process-wide run-creation limits apply to
    // the confirm just like they did to the old form submit.
    let ip = client_ip(&headers, ConnectInfo(info));
    if let Err(rejection) = state.limiter.check(&ip, &state.store).await {
        return too_many_requests_json(&rejection);
    }
    // Squadron Lab: the target folder must exist and be a directory when
    // given (it is copied per lane before any agent runs).
    let target_dir = match body.target_dir.as_deref() {
        None => None,
        Some(raw) if raw.trim().is_empty() => None,
        Some(raw) => {
            let path = std::path::PathBuf::from(raw.trim());
            if !path.is_absolute() {
                return (StatusCode::BAD_REQUEST, "target_dir must be absolute").into_response();
            }
            if !path.is_dir() {
                return (
                    StatusCode::BAD_REQUEST,
                    "target_dir must be an existing directory",
                )
                    .into_response();
            }
            Some(path)
        }
    };
    // Decision 6: a seeded confirmation overrides the target and chains the
    // run — the submitted brief drives ONE lane starting from the kept copy.
    if !body.seed_run_id.as_deref().unwrap_or_default().is_empty() {
        let seed_run_id = body.seed_run_id.as_deref().unwrap_or_default().to_owned();
        let seed_lane_idx = body.seed_lane_idx.unwrap_or(-1);
        if !valid_id(&seed_run_id) {
            return (StatusCode::BAD_REQUEST, "invalid seed run id").into_response();
        }
        let Some(parent) = get_run(&state, &seed_run_id).await else {
            return not_found();
        };
        let Ok(lanes) = state.store.list_lanes(&parent.id).await else {
            return not_found();
        };
        let Some(lane) = lanes.iter().find(|lane| lane.idx == seed_lane_idx) else {
            return (StatusCode::BAD_REQUEST, "no such lane in the seed run").into_response();
        };
        let Some(raw_path) = lane
            .local_path
            .as_deref()
            .map(str::trim)
            .filter(|p| !p.is_empty())
        else {
            return (
                StatusCode::BAD_REQUEST,
                "the lane has no folder copy to continue from",
            )
                .into_response();
        };
        let target_dir = std::path::PathBuf::from(raw_path);
        if !target_dir.is_dir() {
            return (
                StatusCode::BAD_REQUEST,
                "the lane's folder copy is gone from disk",
            )
                .into_response();
        }
        let chain_id = parent
            .chain_id
            .clone()
            .filter(|c| !c.is_empty())
            .unwrap_or_else(|| parent.id.clone());
        let brief_for_seed = if brief.is_empty() {
            parent.brief.clone()
        } else {
            brief
        };
        return match state
            .start_chained_run(brief_for_seed, target_dir, parent.id.clone(), chain_id)
            .await
        {
            Ok(run) => {
                state.limiter.record(&ip, &run.id);
                (
                    StatusCode::CREATED,
                    Json(json!({"run_id": run.id, "n_lanes": run.n_lanes})),
                )
                    .into_response()
            }
            Err(e) => (StatusCode::BAD_REQUEST, Json(json!({"error": e}))).into_response(),
        };
    }
    // F24: the submitted cases DRIVE the pipeline — one execution path with
    // decomposed runs (run row + lanes + slot accounting + start/enqueue).
    match state.start_pipeline_cases(brief, cases, target_dir).await {
        Ok(run) => {
            state.limiter.record(&ip, &run.id);
            (
                StatusCode::CREATED,
                Json(json!({
                    "run_id": run.id,
                    "n_lanes": run.n_lanes,
                })),
            )
                .into_response()
        }
        Err(e) => (StatusCode::INTERNAL_SERVER_ERROR, e).into_response(),
    }
}

/// Review F3 #2: 429 + Retry-After as JSON (the dialog fetch reads the error
/// field and shows it in the dialog).
fn too_many_requests_json(rejection: &Rejection) -> Response {
    (
        StatusCode::TOO_MANY_REQUESTS,
        [(header::RETRY_AFTER, "60")],
        Json(json!({ "error": rejection.message() })),
    )
        .into_response()
}

/// Review F3 #1: best-effort client IP for the per-IP run-creation limit.
/// ONLY `Fly-Client-IP` is trusted: Fly's edge proxy sets it from the real
/// connection, so clients cannot spoof it. Raw `X-Forwarded-For` is never
/// trusted — any client can forge it and rotate the per-IP limit. Without
/// the header (local dev) the socket address is used when the service was
/// made with connect info, else a shared "unknown" bucket.
pub(crate) fn client_ip(headers: &HeaderMap, info: ConnectInfo<SocketAddr>) -> String {
    if let Some(value) = headers.get("fly-client-ip").and_then(|v| v.to_str().ok()) {
        if let Some(first) = value.split(',').next() {
            let ip = first.trim();
            if !ip.is_empty() {
                return ip.to_owned();
            }
        }
    }
    info.0.ip().to_string()
}

// ---------------------------------------------------------------------------
// Runs card grid (decision 9): newest → oldest, chain children to the RIGHT
// of their parent — generations read left → right in scroll-snapped columns.
// ---------------------------------------------------------------------------

/// One chain generation column of one chain row.
pub struct ChainGroup {
    /// Index 0 = the chain root generation; every child run sits one column
    /// further right than its parent.
    pub generations: Vec<Vec<RunCard>>,
}

pub struct RunCard {
    pub id: String,
    pub brief: String,
    pub status: String,
    pub status_chip: String,
    pub cost: String,
    pub created: String,
    pub created_full: String,
    pub n_lanes: i64,
    /// The winner's screenshot when the run is judged AND the capture
    /// settled; None renders the empty-thumb placeholder.
    pub thumb_url: Option<String>,
}

#[derive(Template)]
#[template(path = "cards.html")]
pub struct RunsCardsTemplate {
    pub groups: Vec<ChainGroup>,
}

/// Run status → chip class (F27: the three terminal outcomes render as
/// distinct badges; unknown statuses fall back to neutral).
fn run_status_chip(status: &str) -> &'static str {
    match status {
        "judged" => "chip-success",
        "partial" => "chip-warning",
        "promoted" => "chip-winner",
        "running" => "chip-info chip-pulse",
        "queued" => "chip-neutral chip-pulse",
        "failed" => "chip-error",
        _ => "chip-neutral",
    }
}

/// The polled card-grid fragment (5s htmx poll on the home page).
/// Track D: quality-per-run leaderboard, one row per agent count
/// (`runs.n_lanes`). Render-form strings are built here so the template stays
/// dumb; the numeric work happens in `store::leaderboard`.
#[derive(Template)]
#[template(path = "leaderboard.html")]
pub struct LeaderboardTemplate {
    pub rows: Vec<LeaderboardRow>,
}

pub struct LeaderboardRow {
    pub n_lanes: String,
    pub runs: String,
    pub mean_cost: String,
    pub mean_quality: String,
    pub win_rate_spread: String,
    pub mean_agreement: String,
    pub self_heals: String,
}

async fn leaderboard_page(State(state): State<SharedState>) -> Response {
    fragment_response(&state, "leaderboard", leaderboard_body(&state.store).await)
}

async fn leaderboard_body(store: &Store) -> String {
    let rows = load_leaderboard(store).await;
    let tpl = LeaderboardTemplate { rows };
    tpl.render().unwrap_or_default()
}

/// Track D: render-form leaderboard rows (empty on any store error — the
/// page renders its empty state instead of failing).
async fn load_leaderboard(store: &Store) -> Vec<LeaderboardRow> {
    match store.leaderboard().await {
        Ok(groups) => groups
            .into_iter()
            .map(|g| LeaderboardRow {
                n_lanes: g.n_lanes.to_string(),
                runs: g.runs.to_string(),
                mean_cost: match g.mean_cost {
                    Some(c) => format!("${c:.2}"),
                    None => "-".to_owned(),
                },
                mean_quality: match g.mean_quality {
                    Some(q) => format!("{q:.0}"),
                    None => "-".to_owned(),
                },
                win_rate_spread: match g.win_rate_spread {
                    Some(spread) => format!("{:.0}%", spread * 100.0),
                    None => "-".to_owned(),
                },
                mean_agreement: match g.mean_agreement {
                    Some(rate) => format!("{:.0}%", rate * 100.0),
                    None => "-".to_owned(),
                },
                self_heals: g.self_heals.to_string(),
            })
            .collect(),
        Err(_) => Vec::new(),
    }
}

async fn runs_cards(State(state): State<SharedState>) -> Response {
    let tpl = RunsCardsTemplate {
        groups: load_chain_groups(&state.store).await,
    };
    fragment_response(&state, "runs-cards", tpl.render().unwrap_or_default())
}

/// Polled-fragment dedup (decision 11 side effect): when the rendered
/// fragment is byte-identical to the last one served, respond 204 so htmx
/// skips the swap entirely. Replacing the DOM under a resting cursor every
/// 5 s caused the hover-highlight blink and swallowed card clicks. The cache
/// lives on the app state (per instance), keeping tests isolated.
fn fragment_response(state: &AppState, cache_key: &str, body: String) -> Response {
    use std::collections::hash_map::DefaultHasher;
    use std::hash::{Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    body.hash(&mut hasher);
    let hash = hasher.finish();
    let mut served = state.fragment_cache.lock().expect("fragment cache mutex");
    if served.get(cache_key) == Some(&hash) {
        return StatusCode::NO_CONTENT.into_response();
    }
    served.insert(cache_key.to_owned(), hash);
    HtmlResponse(body).into_response()
}

/// Build the chain layout. Runs list newest → oldest (the store's ORDER BY);
/// each run's generation depth = how many chain ancestors it has; runs are
/// grouped by their chain ROOT, and each group renders as one row with one
/// column per generation. Cycles (never produced, but agent data is data)
/// are cut by the visited guard.
async fn load_chain_groups(store: &Store) -> Vec<ChainGroup> {
    let Ok(runs) = store.list_runs().await else {
        return Vec::new();
    };
    let parent_of: HashMap<&str, &str> = runs
        .iter()
        .filter_map(|r| r.base_run_id.as_deref().map(|p| (r.id.as_str(), p)))
        .collect();
    let root_of = |id: &str| -> String {
        let mut current = id;
        let mut visited = std::collections::HashSet::new();
        while let Some(parent) = parent_of.get(current) {
            if !visited.insert(current.to_owned()) {
                break;
            }
            current = parent;
        }
        current.to_owned()
    };
    let depth_of = |id: &str| -> usize {
        let mut depth = 0usize;
        let mut current = id;
        let mut visited = std::collections::HashSet::new();
        while let Some(parent) = parent_of.get(current) {
            if !visited.insert(current.to_owned()) || depth > MAX_WORKERS {
                break;
            }
            current = parent;
            depth += 1;
        }
        depth
    };

    // Groups in "newest root first" order: the list is already sorted, so
    // first insertion wins the position.
    let mut order: Vec<String> = Vec::new();
    let mut groups: HashMap<String, Vec<(usize, &Run)>> = HashMap::new();
    for run in &runs {
        let root = root_of(&run.id);
        if !groups.contains_key(&root) {
            order.push(root.clone());
        }
        let depth = depth_of(&run.id);
        groups.entry(root).or_default().push((depth, run));
    }

    let mut result = Vec::with_capacity(order.len());
    for root in order {
        let members = groups.remove(&root).unwrap_or_default();
        let max_gen = members.iter().map(|(d, _)| *d).max().unwrap_or(0);
        let mut generations: Vec<Vec<RunCard>> = (0..=max_gen).map(|_| Vec::new()).collect();
        // `members` preserves the store's newest-first order within a group.
        for (depth, run) in members {
            let thumb_url = winner_thumb_url(store, run).await;
            generations[depth.min(max_gen)].push(RunCard {
                id: run.id.clone(),
                brief: run.brief.clone(),
                status: run.status.clone(),
                status_chip: run_status_chip(&run.status).to_owned(),
                cost: match run.total_cost_usd {
                    Some(c) => format!("${c:.2}"),
                    None => "-".to_owned(),
                },
                created: fmt_relative(run.created_at, Utc::now().timestamp_millis()),
                created_full: fmt_utc(run.created_at),
                n_lanes: run.n_lanes,
                thumb_url,
            });
        }
        result.push(ChainGroup { generations });
    }
    result
}

/// The winner lane's screenshot link when its capture settled (`done`).
async fn winner_thumb_url(store: &Store, run: &Run) -> Option<String> {
    let winner = run.winner_lane?;
    let lane = store.get_lane(&run.id, winner).await.ok().flatten()?;
    if lane.screenshot_state.as_deref() != Some("done") {
        return None;
    }
    lane.screenshot_path?;
    Some(format!("/{}/thumb/{winner}", run.id))
}

// ---------------------------------------------------------------------------
// Lanes view (decision 7): the run page. The 5s htmx poll doubles as the
// lane-server TTL heartbeat; opening the view lazily starts the lane servers.
// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "lanes_page.html")]
pub struct LanesPageTemplate {
    pub run_id: String,
    pub brief: String,
    pub status: String,
    pub status_chip: String,
    pub judge_verdict: Option<String>,
    /// Track C: judge agreement label for judged runs; empty otherwise.
    pub judge_agreement: String,
    pub lanes_url: String,
}

#[derive(Template)]
#[template(path = "lanes.html")]
pub struct LanesTemplate {
    pub status: String,
    /// The fragment's own poll target: after the outerHTML swap the new root
    /// re-carries the polling attributes, so the 5s heartbeat never stops.
    pub lanes_url: String,
    pub run_id: String,
    pub lanes: Vec<LaneCardView>,
}

pub struct LaneCardView {
    pub idx: i64,
    pub label: String,
    pub state: String,
    pub state_chip: String,
    pub model: String,
    pub cost: String,
    pub val_verdict: Option<String>,
    pub val_quality: Option<String>,
    pub val_summary: String,
    pub thumb_url: Option<String>,
    /// The raw screenshot state for the empty-thumb placeholder text.
    pub thumb_state: String,
    /// The proxy URL for the lane's live site (decision 7): only when the
    /// lane has a folder copy on disk — the proxy path survives restarts.
    pub live_url: Option<String>,
    /// The registered port while the lane's server is running (lifecycle
    /// manager state; None = stopped — it restarts on demand).
    pub server_port: Option<u16>,
    /// The newest `server` lifecycle event for this lane (restarts surface
    /// as UI events, never silent).
    pub server_note: Option<String>,
    pub error: Option<String>,
    pub is_winner: bool,
    pub detail_url: String,
    pub source_url: String,
    /// Decision 6: the lane has a folder copy on disk — "continue from this
    /// lane" is offered.
    pub seedable: bool,
}

/// Lane state → chip class for the lanes cards.
pub(crate) fn lane_state_chip(state: &str) -> &'static str {
    match state {
        "validated" | "done" => "chip-success",
        "failed" => "chip-error",
        "running" => "chip-info chip-pulse",
        "queued" | "creating" => "chip-neutral chip-pulse",
        _ => "chip-neutral",
    }
}

/// The run page (lanes view). Opening the view is one of the lazy-start
/// triggers (decision 7): the lane servers of this run begin starting in the
/// background, and the polled fragment keeps them alive.
async fn lanes_page(State(state): State<SharedState>, Path(run_id): Path<String>) -> Response {
    if !valid_id(&run_id) {
        return not_found();
    }
    let Some(run) = get_run(&state, &run_id).await else {
        return not_found();
    };
    lazy_start_lane_servers(&state, &run).await;
    // R2 finding 2: viewing the lanes view enqueues pending renders so the
    // polled cards fill in without visiting each lane page first; a terminal
    // run re-adopts failed/pending screenshot lanes (bounded, cooldown).
    if let Ok(lanes) = state.store.list_lanes(&run.id).await {
        for lane in &lanes {
            adopt_screenshot_render(&state, &run, lane);
        }
    }
    let judge_agreement = match state.store.get_run_judge_verdicts(&run.id).await {
        Ok(Some(json)) => {
            let (label, rung) = store::judge_agreement_parts(&json, run.winner_lane);
            match rung {
                Some(rung) => format!("{label} ({rung})"),
                None => label,
            }
        }
        _ => String::new(),
    };
    let tpl = LanesPageTemplate {
        run_id: run.id.clone(),
        brief: run.brief.clone(),
        status: run.status.clone(),
        status_chip: run_status_chip(&run.status).to_owned(),
        judge_verdict: run.judge_verdict.clone(),
        judge_agreement,
        lanes_url: format!("/{}/lanes", run.id),
    };
    HtmlResponse(tpl.render().unwrap_or_default()).into_response()
}

/// The polled lanes fragment — the lifecycle TTL heartbeat: every poll
/// refreshes the run's server TTLs, lazily starts missing servers, and keeps
/// the screenshot adoption alive (same contract the old island/SSE path had).
async fn lanes_fragment(State(state): State<SharedState>, Path(run_id): Path<String>) -> Response {
    if !valid_id(&run_id) {
        return not_found();
    }
    let Some(run) = get_run(&state, &run_id).await else {
        return not_found();
    };
    // Decision 7: the lanes-page poll IS the TTL heartbeat.
    state.lanes.refresh_run(&run.id).await;
    lazy_start_lane_servers(&state, &run).await;
    if let Ok(lanes) = state.store.list_lanes(&run.id).await {
        for lane in &lanes {
            adopt_screenshot_render(&state, &run, lane);
        }
    }
    let lanes = build_lane_cards(&state, &run).await;
    // Dedup the fragment: unchanged lanes must never re-swap the DOM (the
    // 5 s poll replacing content under a resting cursor caused the
    // hover-highlight blink and swallowed card clicks).
    let cache_key = format!("lanes:{}", run.id);
    let tpl = LanesTemplate {
        status: run.status.clone(),
        lanes_url: format!("/{}/lanes", run.id),
        run_id: run.id.clone(),
        lanes,
    };
    fragment_response(&state, &cache_key, tpl.render().unwrap_or_default())
}

/// Decision 6: seed a follow-up run from a manually kept lane — the human
/// override of the judge's winner. The new run is chained (`base_run_id` =
/// the seed run, `chain_id` inherited from the parent chain or the parent id
/// when the parent is a root) and its ONE lane starts from the kept lane's
/// folder copy. Form-encoded (no inline JS under strict CSP); the CSRF token
/// rides the lanes fragment that rendered the button (double-submit cookie).
#[derive(Deserialize)]
struct SeedForm {
    run_id: String,
    lane_idx: i64,
    csrf_token: Option<String>,
}

async fn seed_run(
    State(state): State<SharedState>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<SeedForm>,
) -> Response {
    if !csrf::check(&headers, form.csrf_token.as_deref()) {
        return (StatusCode::FORBIDDEN, "invalid or missing CSRF token").into_response();
    }
    if !valid_id(&form.run_id) {
        return not_found();
    }
    let Some(parent) = get_run(&state, &form.run_id).await else {
        return not_found();
    };
    let Ok(lanes) = state.store.list_lanes(&parent.id).await else {
        return not_found();
    };
    let Some(lane) = lanes.iter().find(|lane| lane.idx == form.lane_idx) else {
        return (
            StatusCode::BAD_REQUEST,
            "no such lane in the seed run".to_owned(),
        )
            .into_response();
    };
    let Some(raw_path) = lane
        .local_path
        .as_deref()
        .map(str::trim)
        .filter(|p| !p.is_empty())
    else {
        return (
            StatusCode::BAD_REQUEST,
            "lane has no folder copy to continue from".to_owned(),
        )
            .into_response();
    };
    let target_dir = std::path::PathBuf::from(raw_path);
    if !target_dir.is_dir() {
        return (
            StatusCode::BAD_REQUEST,
            "the lane's folder copy is gone from disk".to_owned(),
        )
            .into_response();
    }
    let chain_id = parent
        .chain_id
        .clone()
        .filter(|c| !c.is_empty())
        .unwrap_or_else(|| parent.id.clone());
    match state
        .start_chained_run(
            parent.brief.clone(),
            target_dir,
            parent.id.clone(),
            chain_id,
        )
        .await
    {
        Ok(run) => (
            StatusCode::SEE_OTHER,
            [(header::LOCATION, format!("/{}", run.id))],
        )
            .into_response(),
        Err(e) => (StatusCode::BAD_REQUEST, e).into_response(),
    }
}

/// Lazy start trigger: background-start every lane of the run that plausibly
/// has a dev server (folder copy + a persisted run_command — i.e. its
/// implementer finished). Never blocks the response.
async fn lazy_start_lane_servers(state: &AppState, run: &Run) {
    let manager = Arc::clone(&state.lanes);
    let store = state.store.clone();
    let run_id = run.id.clone();
    tokio::spawn(async move {
        manager.ensure_run_lazy(&store, &run_id).await;
    });
}

/// One lanes-fragment card row per lane.
async fn build_lane_cards(state: &AppState, run: &Run) -> Vec<LaneCardView> {
    let Ok(lanes) = state.store.list_lanes(&run.id).await else {
        return Vec::new();
    };
    let mut cards = Vec::with_capacity(lanes.len());
    for lane in &lanes {
        let has_copy = lane
            .local_path
            .as_deref()
            .map(|p| !p.trim().is_empty())
            .unwrap_or(false);
        let live_url = if has_copy {
            Some(format!("/lane/{}/{}/", run.id, lane.idx))
        } else {
            lane.impl_url.clone()
        };
        let label = lane_card_label(lane, lane.idx);
        let server_note = state
            .store
            .latest_lane_event_of_kind(&run.id, lane.idx, "server")
            .await
            .ok()
            .flatten()
            .map(|e| e.payload);
        let server_port = state.lanes.status_port(&run.id, lane.idx).await;
        let val_quality = lane.val_quality.map(|q| format!("{q:.2}"));
        cards.push(LaneCardView {
            idx: lane.idx,
            label,
            state: lane.state.clone(),
            state_chip: lane_state_chip(&lane.state).to_owned(),
            model: lane.impl_model.clone().unwrap_or_default(),
            cost: fmt_cost(lane.cost_usd),
            val_verdict: lane.val_verdict.clone(),
            val_quality,
            // Bounded excerpt (untrusted DATA rule): the card shows a short
            // summary line; the full report lives on the lane detail page.
            val_summary: one_line_clamped(lane.val_summary.as_deref(), 180),
            thumb_url: thumb_url_for(lane),
            thumb_state: lane
                .screenshot_state
                .clone()
                .unwrap_or_else(|| "missing".to_owned()),
            live_url,
            server_port,
            server_note,
            error: lane.error.clone(),
            is_winner: run.winner_lane == Some(lane.idx),
            detail_url: format!("/{}/lane/{}", run.id, lane.idx),
            source_url: format!("/{}/source/{}", run.id, lane.idx),
            seedable: has_copy && state.launch_pipeline,
        });
    }
    cards
}

/// The lane's user-visible label: the case label (or angle) from the
/// persisted variant when present, else "lane N".
fn lane_card_label(lane: &Lane, idx: i64) -> String {
    serde_json::from_str::<Value>(&lane.variant_json)
        .ok()
        .and_then(|v| {
            v.get("label")
                .or_else(|| v.get("angle"))
                .and_then(Value::as_str)
                .map(|s| s.trim().to_owned())
                .filter(|s| !s.is_empty())
        })
        .unwrap_or_else(|| format!("lane {idx}"))
}

/// Bounded, single-line excerpt for a card: control chars flattened, length
/// capped (untrusted DATA rendered as a one-liner).
fn one_line_clamped(text: Option<&str>, cap: usize) -> String {
    text.unwrap_or_default()
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .take(cap)
        .collect()
}

fn thumb_url_for(lane: &Lane) -> Option<String> {
    if lane.screenshot_state.as_deref() != Some("done") {
        return None;
    }
    lane.screenshot_path.as_ref()?;
    Some(format!("/{}/thumb/{}", lane.run_id, lane.idx))
}

// ---------------------------------------------------------------------------
// Lane proxy (decision 7): /lane/{run_id}/{idx}/... forwards to the lane's
// registered 127.0.0.1:<port> server, starting it on demand. The prefix path
// is stable across restarts; HTML/CSS asset paths are rewritten so in-page
// links keep working through the proxy.
// ---------------------------------------------------------------------------

fn proxy_http_client() -> &'static reqwest::Client {
    static CLIENT: OnceLock<reqwest::Client> = OnceLock::new();
    CLIENT.get_or_init(|| {
        reqwest::Client::builder()
            .timeout(std::time::Duration::from_secs(30))
            .redirect(reqwest::redirect::Policy::none())
            .build()
            .unwrap_or_default()
    })
}

/// Hop-by-hop and layer-terminating headers that must not travel.
const SKIP_HEADERS: [&str; 9] = [
    "host",
    "connection",
    "keep-alive",
    "transfer-encoding",
    "upgrade",
    "te",
    "trailer",
    "accept-encoding",
    "content-length",
];

async fn lane_proxy_root(
    State(state): State<SharedState>,
    Path((run_id, idx)): Path<(String, i64)>,
    req: Request,
) -> Response {
    lane_proxy(state, run_id, idx, String::new(), req).await
}

async fn lane_proxy_rest(
    State(state): State<SharedState>,
    Path((run_id, idx, rest)): Path<(String, i64, String)>,
    req: Request,
) -> Response {
    lane_proxy(state, run_id, idx, rest, req).await
}

async fn lane_proxy(
    state: SharedState,
    run_id: String,
    idx: i64,
    rest: String,
    req: Request,
) -> Response {
    if !valid_id(&run_id) {
        return not_found();
    }
    let Some(lane) = state.store.get_lane(&run_id, idx).await.ok().flatten() else {
        return not_found();
    };
    if lane
        .local_path
        .as_deref()
        .map(|p| p.trim().is_empty())
        .unwrap_or(true)
    {
        return (StatusCode::NOT_FOUND, "lane has no folder copy").into_response();
    }
    // The proxy hit is a lifecycle trigger: ensure (start/restart) + TTL
    // refresh in one call.
    let port = match state
        .lanes
        .ensure_running(
            &state.store,
            &LaneKey {
                run_id: run_id.clone(),
                idx,
            },
        )
        .await
    {
        Some(port) => port,
        None => {
            return (
                StatusCode::SERVICE_UNAVAILABLE,
                "lane server is starting or failed to start — retry in a few seconds",
            )
                .into_response()
        }
    };
    if req
        .headers()
        .get(header::CONNECTION)
        .and_then(|v| v.to_str().ok())
        .map(|v| v.to_ascii_lowercase().contains("upgrade"))
        .unwrap_or(false)
    {
        return (
            StatusCode::NOT_IMPLEMENTED,
            "websocket proxying is not supported",
        )
            .into_response();
    }

    let path = if rest.is_empty() {
        String::new()
    } else if rest.starts_with('/') {
        rest
    } else {
        format!("/{rest}")
    };
    let target = match req.uri().query() {
        Some(q) => format!("http://127.0.0.1:{port}{path}?{q}"),
        None => format!("http://127.0.0.1:{port}{path}"),
    };

    let method = Method::from_bytes(req.method().as_str().as_bytes()).unwrap_or(Method::GET);
    let mut forward = proxy_http_client().request(method, &target);
    for (name, value) in req.headers() {
        let name = name.as_str().to_ascii_lowercase();
        if SKIP_HEADERS.contains(&name.as_str()) {
            continue;
        }
        if let (Ok(n), Ok(v)) = (
            reqwest::header::HeaderName::from_bytes(name.as_bytes()),
            reqwest::header::HeaderValue::from_bytes(value.as_bytes()),
        ) {
            forward = forward.header(n, v);
        }
    }
    let body = match axum::body::to_bytes(req.into_body(), MAX_PROXY_BODY_BYTES).await {
        Ok(bytes) => bytes,
        Err(_) => {
            return (
                StatusCode::PAYLOAD_TOO_LARGE,
                "proxy body exceeds the 2 MiB cap",
            )
                .into_response()
        }
    };
    if !body.is_empty() {
        forward = forward.body(body.to_vec());
    }

    let upstream = match forward.send().await {
        Ok(res) => res,
        Err(_) => {
            return (
                StatusCode::BAD_GATEWAY,
                "the lane server did not answer — it may be restarting",
            )
                .into_response()
        }
    };

    let status = StatusCode::from_u16(upstream.status().as_u16()).unwrap_or(StatusCode::OK);
    let content_type = upstream
        .headers()
        .get(header::CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    let mut response_headers: Vec<(String, String)> = upstream
        .headers()
        .iter()
        .filter(|(name, _)| {
            let n = name.as_str().to_ascii_lowercase();
            !SKIP_HEADERS.contains(&n.as_str())
                && n != "content-security-policy"
                && n != "strict-transport-security"
        })
        .map(|(n, v)| {
            (
                n.as_str().to_owned(),
                v.to_str().unwrap_or_default().to_owned(),
            )
        })
        .collect();
    // A same-port redirect target keeps working only if it is rewritten back
    // to the proxy prefix (links must survive restarts).
    if status.is_redirection() {
        if let Some(location) = upstream.headers().get(header::LOCATION) {
            let raw = location.to_str().unwrap_or_default();
            if let Some(stripped) = raw.strip_prefix(&format!("http://127.0.0.1:{port}")) {
                response_headers.retain(|(n, _)| n != "location");
                response_headers.push((
                    "location".to_owned(),
                    format!("/lane/{run_id}/{idx}{stripped}"),
                ));
            }
        }
    }
    let bytes = upstream.bytes().await.unwrap_or_default();
    let mut res = if content_type.starts_with("text/html") {
        let rewritten = rewrite_html(
            &String::from_utf8_lossy(&bytes),
            &format!("/lane/{}/{idx}", run_id),
        );
        Response::new(Body::from(rewritten.into_bytes()))
    } else if content_type.starts_with("text/css") {
        let rewritten = rewrite_css(
            &String::from_utf8_lossy(&bytes),
            &format!("/lane/{}/{idx}", run_id),
        );
        Response::new(Body::from(rewritten.into_bytes()))
    } else {
        Response::new(Body::from(bytes))
    };
    if let Ok(status_header) = header::HeaderValue::from_str(&content_type) {
        res.headers_mut()
            .insert(header::CONTENT_TYPE, status_header);
    }
    for (name, value) in response_headers {
        if let (Ok(n), Ok(v)) = (
            header::HeaderName::from_bytes(name.as_bytes()),
            header::HeaderValue::from_str(&value),
        ) {
            res.headers_mut().insert(n, v);
        }
    }
    res
}

/// Rewrite absolute-path asset/link attributes in proxied HTML so the page's
/// own links keep resolving through the stable proxy prefix.
fn rewrite_html(html: &str, prefix: &str) -> String {
    let mut out = html.to_owned();
    for attr in ["href", "src", "action", "poster"] {
        for quote in ['"', '\''] {
            out = out.replace(
                &format!("{attr}={quote}/"),
                &format!("{attr}={quote}{prefix}/"),
            );
        }
    }
    out
}

/// Same for CSS `url(/...)` references.
fn rewrite_css(css: &str, prefix: &str) -> String {
    css.replace("url(/", &format!("url({prefix}/"))
        .replace("url('/", &format!("url('{prefix}/"))
        .replace("url(\"/", &format!("url(\"{prefix}/"))
}

// ---------------------------------------------------------------------------

#[derive(Template)]
#[template(path = "lane.html")]
pub struct LaneTemplate {
    pub run_id: String,
    pub idx: i64,
    pub state: String,
    pub model: String,
    pub impl_url: Option<String>,
    /// Decision 7: the stable proxy URL for the lane's live site (survives
    /// restarts); the iframe/link uses it over the raw loopback URL.
    pub proxy_url: Option<String>,
    pub build: String,
    pub cost: String,
    pub val_verdict: Option<String>,
    pub val_quality: Option<String>,
    pub val_summary: String,
    pub val_features: Vec<String>,
    pub val_bugs: Vec<String>,
    pub val_security: Vec<String>,
    pub console_tail: String,
    pub error: Option<String>,
    pub screenshot_state: String,
}

/// #32: the lane fields shared by real and fixture lane rendering, so both
/// paths map them identically. Val-report fields are filled per source.
#[derive(Clone)]
pub struct LaneCommon {
    pub idx: i64,
    pub state: String,
    pub model: String,
    pub impl_url: Option<String>,
    /// Whether the lane has a folder copy (the proxy is available then).
    pub has_local: bool,
    pub run_id: String,
    pub build: String,
    pub cost: String,
    pub val_verdict: Option<String>,
    pub console_tail: String,
    pub error: Option<String>,
    pub screenshot_state: String,
}

impl LaneCommon {
    pub fn from_store(lane: &Lane) -> Self {
        Self {
            idx: lane.idx,
            state: lane.state.clone(),
            model: lane.impl_model.clone().unwrap_or_default(),
            impl_url: lane.impl_url.clone(),
            has_local: lane
                .local_path
                .as_deref()
                .map(|p| !p.trim().is_empty())
                .unwrap_or(false),
            run_id: lane.run_id.clone(),
            build: build_time(lane),
            cost: fmt_cost(lane.cost_usd),
            val_verdict: lane.val_verdict.clone(),
            console_tail: lane.console_tail.clone().unwrap_or_default(),
            error: lane.error.clone(),
            screenshot_state: lane.screenshot_state.clone().unwrap_or_default(),
        }
    }

    pub fn from_view(view: &crate::snapshot::LaneSnapshot) -> Self {
        Self {
            idx: view.idx,
            state: view.state.clone(),
            model: view.model.clone().unwrap_or_default(),
            impl_url: view.impl_url.clone(),
            has_local: false,
            run_id: String::new(),
            build: view
                .build_ms
                .map(fmt_build_ms)
                .unwrap_or_else(|| "-".to_owned()),
            cost: fmt_cost(view.cost_usd),
            val_verdict: view.val_verdict.clone(),
            console_tail: view.console_tail.clone().unwrap_or_default(),
            error: None,
            screenshot_state: view.screenshot_state.clone().unwrap_or_default(),
        }
    }

    /// The stable proxy path when the lane has a folder copy; fixture lanes
    /// (no copy) fall back to their raw impl_url. The trailing slash matters:
    /// the lane site's OWN relative URLs must resolve under the prefix.
    pub fn live_url(&self) -> Option<String> {
        if self.has_local {
            Some(format!("/lane/{}/{}/", self.run_id, self.idx))
        } else {
            self.impl_url.clone()
        }
    }
}

impl LaneTemplate {
    pub fn from_common(run_id: &str, c: &LaneCommon) -> Self {
        Self {
            run_id: run_id.to_owned(),
            idx: c.idx,
            state: c.state.clone(),
            model: c.model.clone(),
            impl_url: c.impl_url.clone(),
            proxy_url: c.live_url(),
            build: c.build.clone(),
            cost: c.cost.clone(),
            val_verdict: c.val_verdict.clone(),
            val_quality: None,
            val_summary: String::new(),
            val_features: Vec::new(),
            val_bugs: Vec::new(),
            val_security: Vec::new(),
            console_tail: c.console_tail.clone(),
            error: c.error.clone(),
            screenshot_state: c.screenshot_state.clone(),
        }
    }
}

fn fmt_build_ms(ms: i64) -> String {
    let mins = ms / 60_000;
    if mins >= 60 {
        format!("{}h{}m", mins / 60, mins % 60)
    } else {
        format!("{mins}m")
    }
}

/// Hydrate the persisted validator report (features/bugs/security) for the
/// lane detail view; falls back to empty lists when absent. Legacy
/// string-shaped entries are repaired; placeholder text ("see array") is
/// dropped (F18).
fn validator_report_view(lane: &store::Lane) -> (Vec<String>, Vec<String>, Vec<String>) {
    lane.val_report_json
        .as_deref()
        .and_then(prompts::parse_validator_report)
        .map(|out| (out.features, out.bugs, out.security))
        .unwrap_or_default()
}

/// Review F15 #13: minimal robots policy; the static file wins when present,
/// otherwise the built-in default keeps crawlers fully allowed.
async fn robots_txt(State(state): State<SharedState>) -> Response {
    const DEFAULT: &str = "User-agent: *\nAllow: /\n";
    let body = tokio::fs::read_to_string(state.static_dir.join("robots.txt"))
        .await
        .unwrap_or_else(|_| DEFAULT.to_owned());
    (
        [
            (header::CONTENT_TYPE, "text/plain"),
            (header::CACHE_CONTROL, "max-age=300"),
        ],
        body,
    )
        .into_response()
}

async fn serve_static(State(state): State<SharedState>, Path(path): Path<String>) -> Response {
    if path.is_empty()
        || path
            .split('/')
            .any(|seg| seg.is_empty() || seg == ".." || seg == ".")
    {
        return not_found();
    }
    let full = state.static_dir.join(&path);
    let mime = match full.extension().and_then(|e| e.to_str()) {
        Some("css") => "text/css",
        Some("js") => "text/javascript",
        Some("png") => "image/png",
        Some("svg") => "image/svg+xml",
        Some("ico") => "image/x-icon",
        Some("html") => "text/html",
        Some("json") => "application/json",
        Some("woff2") => "font/woff2",
        Some("woff") => "font/woff",
        _ => "application/octet-stream",
    };
    match tokio::fs::read(&full).await {
        Ok(bytes) => (
            [
                (header::CONTENT_TYPE, mime),
                (header::CACHE_CONTROL, "max-age=300"),
            ],
            bytes,
        )
            .into_response(),
        Err(_) => not_found(),
    }
}

async fn lane_detail(
    State(state): State<SharedState>,
    Path((run_id, idx)): Path<(String, i64)>,
) -> Response {
    if !valid_id(&run_id) {
        return not_found();
    }
    let Some(run) = get_run(&state, &run_id).await else {
        return not_found();
    };
    let Some(lane) = state.store.get_lane(&run_id, idx).await.ok().flatten() else {
        return not_found();
    };
    // Opening a lane detail is also a lazy-start trigger (decision 7): the
    // proxy iframe works on the next load even when the server was culled.
    lazy_start_lane_servers(&state, &run).await;
    state.lanes.refresh_run(&run.id).await;
    let common = LaneCommon::from_store(&lane);
    let mut lane_tpl = LaneTemplate::from_common(run.id.as_str(), &common);
    let (val_features, val_bugs, val_security) = validator_report_view(&lane);
    lane_tpl.val_quality = lane.val_quality.map(|q| format!("{q:.2}"));
    lane_tpl.val_summary = lane.val_summary.clone().unwrap_or_default();
    lane_tpl.val_features = val_features;
    lane_tpl.val_bugs = val_bugs;
    lane_tpl.val_security = val_security;
    // #3: viewing a lane also triggers the lazy screenshot render. The
    // terminal-run re-adoption (failed/pending re-render, bounded) rides the
    // same entry.
    adopt_screenshot_render(&state, &run, &lane);
    HtmlResponse(lane_tpl.render().unwrap_or_default()).into_response()
}

async fn thumb(
    State(state): State<SharedState>,
    Path((run_id, idx)): Path<(String, i64)>,
) -> Response {
    if !valid_id(&run_id) {
        return not_found();
    }
    let Some(lane) = state.store.get_lane(&run_id, idx).await.ok().flatten() else {
        return not_found();
    };
    // #3: first view triggers the lazy render for lanes that have not been
    // rendered yet (pending or failed-before-render).
    enqueue_pending_render(&state.screenshots, &run_id, &lane);
    let Some(state_str) = lane.screenshot_state else {
        return not_found();
    };
    if state_str != "done" {
        return not_found();
    }
    let Some(path) = lane.screenshot_path else {
        return not_found();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut res = Response::new(Body::from(bytes));
            let headers = res.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("image/png"),
            );
            headers.insert(
                header::CACHE_CONTROL,
                header::HeaderValue::from_static("max-age=60"),
            );
            res
        }
        Err(_) => not_found(),
    }
}

async fn source(
    State(state): State<SharedState>,
    Path((run_id, idx)): Path<(String, i64)>,
) -> Response {
    if !valid_id(&run_id) {
        return not_found();
    }
    let Some(lane) = state.store.get_lane(&run_id, idx).await.ok().flatten() else {
        return not_found();
    };
    let Some(path) = lane.tarball_path else {
        return not_found();
    };
    match tokio::fs::read(&path).await {
        Ok(bytes) => {
            let mut res = Response::new(Body::from(bytes));
            let headers = res.headers_mut();
            headers.insert(
                header::CONTENT_TYPE,
                header::HeaderValue::from_static("application/gzip"),
            );
            headers.insert(
                header::CONTENT_DISPOSITION,
                header::HeaderValue::from_str(&format!(
                    "attachment; filename=\"lane-{idx}.tar.gz\""
                ))
                .unwrap_or_else(|_| header::HeaderValue::from_static("attachment")),
            );
            res
        }
        Err(_) => not_found(),
    }
}

async fn get_run(state: &AppState, run_id: &str) -> Option<Run> {
    state.store.get_run(run_id).await.ok()?
}

/// R2-3#5: single helper every `{run_id}` extractor routes through (web + API).
pub(crate) fn valid_id(id: &str) -> bool {
    // #31: canonical ID validation shared with the store layer; also used by
    // the API routes so every {run_id} extractor goes through one helper.
    store::is_valid_run_id(id)
}

/// R2-3#5: shared brief cap for the web form and the JSON API.
pub(crate) fn valid_brief_len(brief: &str) -> bool {
    brief.chars().count() <= crate::api::MAX_BRIEF_CHARS
}

/// Relative age for the runs cards ("2h ago"); falls back to a short date
/// (no milliseconds) once the run is older than a week.
pub fn fmt_relative(ms: i64, now_ms: i64) -> String {
    let diff = (now_ms - ms).max(0);
    let mins = diff / 60_000;
    if mins < 1 {
        return "just now".to_owned();
    }
    if mins < 60 {
        return format!("{mins}m ago");
    }
    let hours = mins / 60;
    if hours < 24 {
        return format!("{hours}h ago");
    }
    let days = hours / 24;
    if days < 7 {
        return format!("{days}d ago");
    }
    match Utc.timestamp_millis_opt(ms).single() {
        Some(t) => t.format("%b %d %H:%M").to_string(),
        None => "-".to_owned(),
    }
}

fn build_time(lane: &Lane) -> String {
    match (lane.impl_started_at, lane.val_started_at) {
        (Some(start), Some(end)) if end >= start => fmt_build_ms(end - start),
        _ => "-".to_owned(),
    }
}

pub(crate) fn fmt_cost(cost: Option<f64>) -> String {
    match cost {
        Some(c) => format!("${c:.2}"),
        None => "-".to_owned(),
    }
}

pub fn fmt_utc(ms: i64) -> String {
    match Utc.timestamp_millis_opt(ms).single() {
        Some(t) => t.format("%Y-%m-%d %H:%M:%S%.3fZ").to_string(),
        None => "-".to_owned(),
    }
}

fn not_found() -> Response {
    let tpl = NotFoundTemplate;
    let html = tpl.render().unwrap_or_default();
    (StatusCode::NOT_FOUND, HtmlResponse(html)).into_response()
}

#[derive(Template)]
#[template(path = "404.html")]
struct NotFoundTemplate;

/// R2 finding 2: enqueue a lazy screenshot render for a lane whose render has
/// not started (or queued) yet, without blocking the response.
fn enqueue_pending_render(queue: &orchestrator::ScreenshotQueue, run_id: &str, lane: &Lane) {
    let Some(url) = lane.impl_url.clone() else {
        return;
    };
    let current = lane.screenshot_state.clone().unwrap_or_default();
    if current.is_empty() || current == "pending" || current == "queued" {
        let queue = queue.clone();
        let rid = run_id.to_owned();
        let idx = lane.idx;
        tokio::spawn(async move {
            queue.request(&rid, idx, &url).await;
        });
    }
}

/// R2 backlog (screenshot failed-state re-adoption): on a TERMINAL run a lane
/// screenshot that is still `pending` (never attempted — the queue drained at
/// terminal time, or the judge-time 200 gate skipped it) or `failed`
/// (attempted and settled without a frame) never resolves: `request` adopts a
/// persisted terminal state and would return it forever. Viewing the run
/// re-adopts both through ONE bounded re-render attempt — the capture gate
/// decides live/dead, and a still-dead lane settles back to
/// `failed` with no frame. The guard is the requeue-cooldown shape: at most
/// one re-adoption per lane per hour, persisted as a `screenshot_requeue`
/// lane event so it survives restarts — a permanently-dead lane must not
/// re-render on every view.
const SCREENSHOT_REQUEUE_COOLDOWN_MS: i64 = 60 * 60 * 1000;
const EVENT_SCREENSHOT_REQUEUE: &str = "screenshot_requeue";

/// One lane on one page view: pick the lazy screenshot path. A live run keeps
/// the fresh-attempt adoption (`enqueue_pending_render` — never-started
/// renders only); a terminal run re-adopts every not-done screenshot state
/// through the bounded, cooldown-gated requeue.
fn adopt_screenshot_render(state: &AppState, run: &Run, lane: &Lane) {
    if is_terminal_status(&run.status) {
        requeue_terminal_screenshot(&state.store, &state.screenshots, &run.id, lane);
        return;
    }
    enqueue_pending_render(&state.screenshots, &run.id, lane);
}

/// Spawn the bounded terminal-run re-adoption for one lane (never blocks the
/// page render). `done` needs nothing; `queued`/`rendering` on a terminal run
/// are stale leftovers (e.g. a restart mid-render) — exactly what requeue
/// re-sends; an attempt genuinely still in flight is deduped by the queue's
/// in-memory map.
fn requeue_terminal_screenshot(
    store: &Store,
    queue: &orchestrator::ScreenshotQueue,
    run_id: &str,
    lane: &Lane,
) {
    let Some(url) = lane.impl_url.clone() else {
        return;
    };
    if lane.screenshot_state.as_deref() == Some("done") {
        return;
    }
    let store = store.clone();
    let queue = queue.clone();
    let rid = run_id.to_owned();
    let idx = lane.idx;
    tokio::spawn(async move {
        // Bounded retry guard: the newest screenshot_requeue event timestamps
        // the last re-adoption; inside the cooldown window the view is a no-op.
        if let Ok(Some(event)) = store
            .latest_lane_event_of_kind(&rid, idx, EVENT_SCREENSHOT_REQUEUE)
            .await
        {
            if store::now_ms() - event.ts < SCREENSHOT_REQUEUE_COOLDOWN_MS {
                return;
            }
        }
        let _ = store
            .append_lane_event(
                &rid,
                idx,
                store::now_ms(),
                EVENT_SCREENSHOT_REQUEUE,
                "terminal-run view re-adopted the screenshot render (bounded: at most one \
                 requeue per lane per hour; the capture gate settles it done or failed)",
            )
            .await;
        queue.requeue(&rid, idx, &url).await;
    });
}

#[cfg(test)]
mod client_ip_tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    fn headers(pairs: &[(&str, &str)]) -> HeaderMap {
        let mut map = HeaderMap::new();
        for (name, value) in pairs {
            map.insert(
                axum::http::HeaderName::from_bytes(name.as_bytes()).unwrap(),
                axum::http::HeaderValue::from_str(value).unwrap(),
            );
        }
        map
    }

    fn socket() -> ConnectInfo<SocketAddr> {
        ConnectInfo("10.1.2.3:4321".parse().unwrap())
    }

    /// Security review F36: a spoofed `X-Forwarded-For` must be ignored —
    /// trusting it let a client rotate the per-IP run limit for free.
    #[test]
    fn spoofed_x_forwarded_for_is_ignored() {
        let h = headers(&[("x-forwarded-for", "6.6.6.6, 7.7.7.7")]);
        assert_eq!(client_ip(&h, socket()), "10.1.2.3");
    }

    /// `fly-client-ip` is edge-set (unspoofable) and wins over anything else.
    #[test]
    fn fly_client_ip_wins() {
        let h = headers(&[("x-forwarded-for", "6.6.6.6"), ("fly-client-ip", "5.5.5.5")]);
        assert_eq!(client_ip(&h, socket()), "5.5.5.5");
    }

    /// Local dev has no proxy headers: the socket address is the identity.
    #[test]
    fn socket_fallback_without_headers() {
        assert_eq!(client_ip(&headers(&[]), socket()), "10.1.2.3");
    }
}
