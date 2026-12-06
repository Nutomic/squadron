#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use http_body_util::BodyExt;
use orchestrator::PipelineConfig;
use store::Store;
use tower::ServiceExt;

use squadron::lifecycle::LaneManager;
use squadron::{router, AppState};

const STATIC_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/static");

/// The F3 per-IP rate limit reads the socket address through ConnectInfo;
/// oneshot tests mock it (production uses into_make_service_with_connect_info).
const MOCK_CONNECT_INFO: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1234);

async fn app() -> (axum::Router, Store) {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    // Squadron Lab: an endpoint is configured, so the home page renders the
    // launch form (not the first-start settings panel) and the machine LLM
    // stays None (no api_key) — the deterministic fallbacks stay in play.
    store
        .set_config("base_url", "https://lab.local/v1/chat/completions")
        .await
        .unwrap();
    let state = AppState::new(store.clone(), PipelineConfig::default())
        .with_fixtures(true)
        .with_static_dir(PathBuf::from(STATIC_DIR))
        .without_pipeline();
    let app = router(Arc::new(state)).layer(axum::extract::connect_info::MockConnectInfo(
        MOCK_CONNECT_INFO,
    ));
    (app, store)
}

/// Like `app`, but also returns the shared lane-server manager so router
/// tests can observe the lifecycle registry (decision 7).
async fn app_with_lanes() -> (axum::Router, Store, Arc<LaneManager>) {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    store
        .set_config("base_url", "https://lab.local/v1/chat/completions")
        .await
        .unwrap();
    let state = AppState::new(store.clone(), PipelineConfig::default())
        .with_fixtures(true)
        .with_static_dir(PathBuf::from(STATIC_DIR))
        .without_pipeline();
    let lanes = Arc::clone(&state.lanes);
    let app = router(Arc::new(state)).layer(axum::extract::connect_info::MockConnectInfo(
        MOCK_CONNECT_INFO,
    ));
    (app, store, lanes)
}

async fn body_string(body: Body) -> String {
    String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

/// Issue a GET that renders a form and return the double-submit CSRF token
/// (from the squadron_csrf Set-Cookie header) — review F3 #3.
async fn csrf_token_for(app: &axum::Router, uri: &str) -> String {
    let res = app
        .clone()
        .oneshot(Request::builder().uri(uri).body(Body::empty()).unwrap())
        .await
        .unwrap();
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("form GET must set the squadron_csrf cookie")
        .to_owned();
    cookie
        .strip_prefix("squadron_csrf=")
        .and_then(|rest| rest.split(';').next())
        .filter(|t| !t.is_empty())
        .expect("squadron_csrf cookie must carry a token")
        .to_owned()
}

/// Wave C: the confirm posts the edited cases as JSON (the dialog flow
/// replaced the form submit); the CSRF token rides in body + cookie.
async fn post_run(app: &axum::Router, body: serde_json::Value) -> axum::http::Response<Body> {
    let token = csrf_token_for(app, "/").await;
    let mut json = body;
    json["csrf_token"] = serde_json::json!(token);
    let req = Request::builder()
        .method("POST")
        .uri("/runs")
        .header(header::CONTENT_TYPE, "application/json")
        .header(header::COOKIE, format!("squadron_csrf={token}"))
        .body(Body::from(json.to_string()))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

fn cases_json(n: usize, brief: &str) -> serde_json::Value {
    serde_json::json!({
        "brief": brief,
        "cases": (0..n)
            .map(|i| serde_json::json!({"label": format!("w{i}"), "impl_prompt": format!("prompt {i}")}))
            .collect::<Vec<_>>()
    })
}

/// Wave C / decision 9: the landing page carries the brief textarea, sample
/// chips, the dialog island mount, and the lane-count dropdown NEXT TO the
/// prompt input (`auto` default + explicit 1–8).
#[tokio::test]
async fn index_renders_form_chips_dropdown_and_dialog_island() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"name="brief""#));
    assert!(html.contains("launch-island"));
    assert!(html.contains("data-csrf-token"));
    // Decision 9: the lane-count dropdown with `auto` first, then 1..=8.
    assert!(html.contains(r#"id="lane-count""#));
    assert!(html.contains(r#"<option value="auto">auto — the planner decides</option>"#));
    assert!(html.contains(r#"<option value="1">1 lane</option>"#));
    assert!(html.contains(r#"<option value="8">8 lanes</option>"#));
    assert!(!html.contains(r#"<option value="9""#), "hard cap is 8");
    assert!(html.contains("Netscape-era"));
    assert!(html.contains("arcade"));
    assert!(html.contains("Sprite product"));
    // The runs card grid mounts on the home page (decision 9) and polls the
    // fragment every 5s (decision 11 — htmx polling only).
    assert!(html.contains(r#"id="runs-list""#));
    assert!(html.contains(r#"hx-get="/runs/cards""#));
    assert!(html.contains("every 5s"));
}

/// Decision 9: an explicit lane count flows preview → confirm; the confirm
/// enforces "exactly N workers".
#[tokio::test]
async fn confirm_with_explicit_lane_count_enforces_exactly_n() {
    let (app, store) = app().await;
    // Match: run created with exactly N lanes.
    let res = post_run(
        &app,
        serde_json::json!({"brief": "explicit count", "lane_count": 3,
            "cases": (0..3).map(|i| serde_json::json!({"label": format!("w{i}"), "impl_prompt": format!("p{i}")})).collect::<Vec<_>>()}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let value: serde_json::Value =
        serde_json::from_str(&body_string(res.into_body()).await).unwrap();
    assert_eq!(value["n_lanes"], serde_json::json!(3));

    // Mismatch: "exactly N lanes" is a contract, not a hint.
    let res = post_run(
        &app,
        serde_json::json!({"brief": "mismatch", "lane_count": 4, "cases": cases_json(2, "x")["cases"]}),
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let body = body_string(res.into_body()).await;
    assert!(body.contains("lane_count"), "body: {body}");

    // Out-of-range explicit counts are rejected before anything persists.
    for n in [0usize, 9] {
        let res = post_run(
            &app,
            serde_json::json!({"brief": "range", "lane_count": n, "cases": cases_json(2, "x")["cases"]}),
        )
        .await;
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "lane_count={n}");
    }
    assert_eq!(store.list_runs().await.unwrap().len(), 1);
}

#[tokio::test]
async fn confirm_creates_run_and_lanes_from_cases() {
    let (app, store) = app().await;
    let res = post_run(&app, cases_json(5, "Build a retro terminal portfolio")).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let value: serde_json::Value =
        serde_json::from_str(&body_string(res.into_body()).await).unwrap();
    let run_id = value["run_id"].as_str().unwrap().to_owned();
    assert_eq!(value["n_lanes"], serde_json::json!(5));
    let run = store.get_run(&run_id).await.unwrap().unwrap();
    assert_eq!(run.status, "queued");
    assert_eq!(run.n_lanes, 5);
    let lanes = store.list_lanes(&run_id).await.unwrap();
    assert_eq!(lanes.len(), 5);
    assert!(lanes.iter().all(|l| l.state == "queued"));
}

#[tokio::test]
async fn confirm_requires_cases_and_owns_lane_count() {
    let (app, store) = app().await;
    // No cases at all: 400, nothing persisted.
    let res = post_run(&app, serde_json::json!({"brief": "   ", "cases": []})).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    assert!(store.list_runs().await.unwrap().is_empty());
    // The dialog owns the lane count: 2 workers is valid (no clamping).
    let res = post_run(&app, cases_json(2, "tiny site")).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    let value: serde_json::Value =
        serde_json::from_str(&body_string(res.into_body()).await).unwrap();
    let run = store
        .get_run(value["run_id"].as_str().unwrap())
        .await
        .unwrap()
        .unwrap();
    assert_eq!(run.n_lanes, 2);
}

/// Decision 9: the runs card grid — newest → oldest, one card per run with
/// prompt text, status and cost.
#[tokio::test]
async fn runs_cards_list_runs_newest_first() {
    let (app, store) = app().await;
    let older = store
        .create_run("an older site about sleeping VMs", 4, 1_732_020_000_000)
        .await
        .unwrap();
    let newer = store
        .create_run("a NEWER site about awake VMs", 2, 1_732_020_999_000)
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"id="runs-list""#));
    assert!(html.contains("an older site about sleeping VMs"));
    assert!(html.contains("a NEWER site about awake VMs"));
    assert!(html.contains("queued"));
    assert!(html.contains("chip"));
    // Newest first: the newer run's card appears before the older one.
    let newer_at = html.find("a NEWER site about awake VMs").unwrap();
    let older_at = html.find("an older site about sleeping VMs").unwrap();
    assert!(newer_at < older_at, "runs must render newest → oldest");
    let _ = (older, newer);
}

/// Decision 9: chain children render to the RIGHT of their parent — the
/// child's card sits inside a LATER generation column of the same chain row.
#[tokio::test]
async fn chain_children_render_to_the_right_of_their_parent() {
    let (app, store) = app().await;
    let parent = store
        .create_run("the parent arcade build", 2, 1_732_020_000_000)
        .await
        .unwrap();
    let child = store
        .create_chained_run(
            "follow-up: darker palette",
            2,
            1_732_020_500_000,
            &parent.id,
            "chain-1",
        )
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    // One chain row holds both runs; two generation columns.
    assert_eq!(html.matches("chain-row").count(), 1, "html: {html}");
    assert_eq!(html.matches(r#"class="chain-col""#).count(), 2);
    let parent_at = html.find("the parent arcade build").unwrap();
    let child_at = html.find("follow-up: darker palette").unwrap();
    assert!(
        parent_at < child_at,
        "the child must render to the RIGHT of its parent: {html}"
    );
    let _ = child;
}

/// The 5s htmx poll swaps the fragment under ONE stable id: exactly one
/// `id="runs-list"` per response (the calibration-duplicate class of bug).
#[tokio::test]
async fn runs_cards_fragment_carries_exactly_one_runs_list_id() {
    let (app, store) = app().await;
    store
        .create_run("grid test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    let frag = body_string(
        app.clone()
            .oneshot(
                Request::builder()
                    .uri("/runs/cards")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap()
            .into_body(),
    )
    .await;
    assert_eq!(
        frag.matches(r#"id="runs-list""#).count(),
        1,
        "fragment carries exactly one #runs-list: {frag}"
    );
}

/// Decision 9: the empty card grid renders its own empty state, no cards.
#[tokio::test]
async fn runs_cards_empty_state() {
    let (app, _) = app().await;
    let res = app
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("No runs yet"));
    assert!(html.contains("prompt bar above"));
    assert!(
        !html.contains("run-card"),
        "no cards in the empty state: {html}"
    );
    // Strict CSP: no inline styles anywhere in the fragment.
    assert!(!html.contains(r#"style=""#));
    assert!(!html.contains("<table"), "no legacy table in the card grid");
}

/// Decision 7/11: the lanes view is a server-rendered page whose grid is an
/// htmx fragment polled every 5s (the TTL heartbeat) — no SSE, no island.
#[tokio::test]
async fn lanes_view_renders_htmx_poll_with_strict_csp() {
    let (app, store) = app().await;
    let run = store
        .create_run("gallery test", 3, 1_732_020_000_000)
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let csp = res
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    let referrer = res.headers().get("referrer-policy").unwrap().clone();
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"id="lanes-grid""#));
    assert!(html.contains(&format!(r#"hx-get="/{}/lanes""#, run.id)));
    assert!(html.contains("every 5s"));
    assert!(
        !html.contains("text/event-stream"),
        "no SSE anywhere (decision 11)"
    );
    assert!(csp.contains("default-src 'self'"));
    assert!(csp.contains("script-src 'self'"));
    assert!(!csp.contains("sprites.app"), "no legacy sprite origins");
    assert_eq!(referrer, "no-referrer");
}

/// Terminal runs render their settled status server-side (no reconnecting
/// live dot — the old SSE hydrate path is gone with the island).
#[tokio::test]
async fn lanes_view_renders_terminal_status_settled() {
    let (app, store) = app().await;
    let run = store
        .create_run("terminal lanes test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store
        .finish_run(
            &run.id,
            "judged",
            "winner card",
            0,
            Some(1.0),
            1_732_020_999_000,
        )
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(r#"class="chip chip-success">judged"#),
        "{html}"
    );
    assert!(
        html.contains("winner card"),
        "the judge verdict renders: {html}"
    );
}

/// F25: the run page shows the FULL user prompt (brief) prominently at the
/// top, server-rendered (no JS required).
#[tokio::test]
async fn run_page_shows_the_full_brief() {
    let (app, store) = app().await;
    let brief = "a nine-arcade-machine museum for sleepy VMs — the FULL prompt stays visible";
    let run = store.create_run(brief, 3, 1_732_020_000_000).await.unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(brief),
        "run page must show the full brief: {html}"
    );
    assert!(html.contains("Prompt"), "prompt card label: {html}");
}

#[tokio::test]
async fn unknown_run_404() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/nope-nope-nope")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

/// Decision 11: the lanes fragment replaces the SSE snapshot — the 5s poll
/// payload carries the same per-lane data (state, cost, idx).
#[tokio::test]
async fn lanes_fragment_carries_lane_state_and_cost() {
    let (app, store) = app().await;
    let run = store
        .create_run("lanes fragment test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store.insert_lane(&run.id, 1, "{}").await.unwrap();
    store
        .start_impl(
            &run.id,
            0,
            Some("/tmp/lane-0"),
            "glm-5.3-flash",
            1_732_020_000_000,
            1_732_056_000_000,
        )
        .await
        .unwrap();
    store
        .update_lane_state(&run.id, 0, "running")
        .await
        .unwrap();
    store.add_lane_cost(&run.id, 0, 0.25).await.unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lanes", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        !res.headers()
            .get(header::CONTENT_TYPE)
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream"),
        "the poll is a plain HTML fragment, not SSE"
    );
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"id="lanes-grid""#));
    for needle in ["$0.25", "running", "glm-5.3-flash", "0.25"] {
        assert!(html.contains(needle), "missing {needle}: {html}");
    }
}

/// F25: the lanes fragment shows each lane's user-visible case label.
#[tokio::test]
async fn lanes_fragment_carries_case_labels() {
    let (app, store) = app().await;
    let run = store
        .create_run("lane label test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store
        .insert_lane(
            &run.id,
            0,
            r#"{"label":"green","impl_prompt":"green arcade landing page for the brief"}"#,
        )
        .await
        .unwrap();
    // A variant-only lane (no label/angle key) falls back to "lane N".
    store
        .insert_lane(&run.id, 1, r#"{"stack":"s","tone":"t"}"#)
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lanes", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("green"), "case label renders: {html}");
    assert!(
        html.contains("lane 1"),
        "variant-only lane falls back: {html}"
    );
    assert!(
        !html.contains("green arcade landing page for the brief"),
        "case PROMPTS are detail-page material, not card labels: {html}"
    );
}

/// Decision 7: a lane with a folder copy gets its live link through the
/// STABLE proxy path (survives restarts), not a raw loopback URL.
#[tokio::test]
async fn lanes_fragment_links_live_through_the_proxy() {
    let (app, store) = app().await;
    let run = store
        .create_run("proxy link test", 1, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_impl(&run.id, 0, Some("/tmp/lane-0"), "m", 0, 0)
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lanes", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(&format!(r#"href="/lane/{}/0/""#, run.id)),
        "live link must use the proxy path: {html}"
    );
}

/// Decision 7: the lane detail's live preview routes through the proxy path
/// (the iframe src is the proxy; the raw loopback URL only labels the bar).
#[tokio::test]
async fn lane_detail_renders_sandboxed_iframe_through_the_proxy() {
    let (app, store) = app().await;
    let run = store
        .create_run("detail test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_impl(
            &run.id,
            0,
            Some("/tmp/lane-0"),
            "glm-5.3-flash",
            1_732_020_000_000,
            1_732_056_000_000,
        )
        .await
        .unwrap();
    store
        .set_lane_impl_url(&run.id, 0, Some("http://127.0.0.1:8081/"))
        .await
        .unwrap();
    store
        .finish_validation(
            &run.id,
            0,
            "pass",
            "<script>alert('xss')</script> Features: nice page, good colors.",
            8.5,
        )
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lane/0", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"sandbox="allow-scripts""#));
    assert!(!html.contains("allow-same-origin"));
    assert!(!html.contains("allow-forms"));
    assert!(!html.contains("allow-top-navigation"));
    assert!(html.contains(r#"referrerpolicy="no-referrer""#));
    assert!(
        html.contains(&format!(r#"src="/lane/{}/0/""#, run.id)),
        "the iframe loads through the proxy: {html}"
    );
    assert!(
        html.contains("http://127.0.0.1:8081/"),
        "the raw URL is the address-bar label: {html}"
    );
    assert!(html.contains("&lt;script&gt;"));
    assert!(!html.contains("<script>alert"));
    assert!(html.contains("Features: nice page"));
}

/// F18: the lane page renders the report arrays as lists (not raw
/// "see array" strings) and the quality score as a plain number without the
/// broken "/10" denominator.
#[tokio::test]
async fn lane_detail_renders_report_arrays_and_plain_quality_number() {
    let (app, store) = app().await;
    let run = store
        .create_run("report arrays test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .start_impl(
            &run.id,
            0,
            Some("/tmp/lane-0"),
            "glm-5.3-flash",
            1_732_020_000_000,
            1_732_056_000_000,
        )
        .await
        .unwrap();
    store
        .finish_validation(&run.id, 0, "pass", "detailed report", 71.5)
        .await
        .unwrap();
    let report = serde_json::json!({
        "verdict": "pass",
        "features": ["paddle controls", "score table"],
        "bugs": ["ball clips through wall", "see array"],
        "security": [],
        "quality_score": 71.5,
        "summary": "detailed report"
    })
    .to_string();
    store
        .set_validator_report(&run.id, 0, &report)
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lane/0", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("quality 71.50"), "html: {html}");
    assert!(!html.contains("/ 10"), "html: {html}");
    assert!(html.contains("<li>paddle controls</li>"), "html: {html}");
    assert!(html.contains("<li>score table</li>"), "html: {html}");
    assert!(
        html.contains("<li>ball clips through wall</li>"),
        "html: {html}"
    );
    assert!(
        !html.contains("see array"),
        "placeholder text must not render: {html}"
    );
    assert!(
        !html.contains("Security"),
        "empty security list renders no section: {html}"
    );
}

/// F31: the tokei button/dialog and its one-off fragment endpoint are gone.
#[tokio::test]
async fn tokei_dialog_and_endpoint_are_gone() {
    let (app, store) = app().await;
    let run = store
        .create_run("dialog removal test", 1, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lane/0/tokei", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    for uri in [format!("/{}", run.id), format!("/{}/lane/0", run.id)] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let html = body_string(res.into_body()).await;
        assert!(
            !html.contains("tokei"),
            "tokei UI must be gone: {uri}: {html}"
        );
    }
}

#[tokio::test]
async fn thumb_gated_on_done_state() {
    let (app, store) = app().await;
    let run = store
        .create_run("thumb test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    let png = std::env::temp_dir().join(format!("squadron-test-{}.png", std::process::id()));
    std::fs::write(&png, b"\x89PNG fake bytes").unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/thumb/0", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
    store
        .set_artifacts(&run.id, 0, "t.tar.gz", "{}", "log")
        .await
        .unwrap();
    store
        .set_screenshot_state(&run.id, 0, "done", Some(png.to_str().unwrap()))
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/thumb/0", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let _ = std::fs::remove_file(&png);
}

/// Decision 9: a judged run's card shows the WINNER's screenshot.
#[tokio::test]
async fn run_card_carries_winner_screenshot_when_captured() {
    let (app, store) = app().await;
    let run = store
        .create_run("winner thumb test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store.insert_lane(&run.id, 1, "{}").await.unwrap();
    let png = std::env::temp_dir().join(format!("squadron-winner-{}.png", std::process::id()));
    std::fs::write(&png, b"\x89PNG fake bytes").unwrap();
    store
        .set_screenshot_state(&run.id, 1, "done", Some(png.to_str().unwrap()))
        .await
        .unwrap();
    store
        .finish_run(
            &run.id,
            "judged",
            "winner card",
            1,
            Some(1.0),
            1_732_020_999_000,
        )
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(&format!(r#"src="/{}/thumb/1""#, run.id)),
        "the winner's screenshot renders on the card: {html}"
    );
    let _ = std::fs::remove_file(&png);
}

#[tokio::test]
async fn source_download_serves_tarball_attachment() {
    let (app, store) = app().await;
    let run = store
        .create_run("tar test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    let tar = std::env::temp_dir().join(format!("squadron-test-{}.tar.gz", std::process::id()));
    std::fs::write(&tar, b"fake gzip bytes").unwrap();
    store
        .set_artifacts(&run.id, 0, tar.to_str().unwrap(), "{}", "log")
        .await
        .unwrap();
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/source/0", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let headers = res.headers();
    assert!(headers
        .get(header::CONTENT_DISPOSITION)
        .unwrap()
        .to_str()
        .unwrap()
        .contains("lane-0.tar.gz"));
    let _ = std::fs::remove_file(&tar);
}

#[tokio::test]
async fn fixture_snapshot_matches_contract() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/__fixtures/run")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let json = body_string(res.into_body()).await;
    for key in [
        "\"winnerLane\":1",
        "\"judgeVerdict\":",
        "\"judgeCaseFulfillment\":{\"state\":\"fulfilled\",\"evidence\":",
        "\"thumbnailDataUrl\":\"data:image/png;base64,",
        "\"costSeries\":",
        "\"consoleTail\":",
        "\"screenshotState\":\"done\"",
        "\"screenshotState\":\"pending\"",
        "\"state\":\"failed\"",
        "\"state\":\"validated\"",
        "\"revisions\":0",
        "\"revisions\":2",
        "\"valVerdict\":\"pass\"",
        "\"implUrl\":",
    ] {
        assert!(json.contains(key), "fixture missing {key}");
    }
    let lanes: Vec<serde_json::Value> = serde_json::from_str::<serde_json::Value>(&json)
        .unwrap()
        .get("lanes")
        .unwrap()
        .as_array()
        .unwrap()
        .clone();
    assert_eq!(lanes.len(), 3);
}

/// The fixture lanes page + polled fragment render without SSE (decision 11).
#[tokio::test]
async fn fixture_lanes_page_and_fragment_served() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/__fixtures/lanes-page")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"hx-get="/__fixtures/lanes""#));
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/__fixtures/lanes")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"id="lanes-grid""#));
    assert!(html.contains("fixture lane 1"));
    assert!(html.contains("winner"));
    assert!(
        !html.contains("text/event-stream"),
        "no SSE in the fixture UI"
    );
}

#[tokio::test]
async fn static_files_served_with_traversal_blocked() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/static/island.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(res.headers().get(header::CONTENT_TYPE).unwrap(), "text/css");
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/static/../src/lib.rs")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::NOT_FOUND);
}

#[tokio::test]
async fn api_json_routes_coexist_with_ui_pages() {
    let (app, store) = app().await;
    let run = store
        .create_run("api test", 3, 1_732_020_000_000)
        .await
        .unwrap();
    for uri in [
        "/api/runs".to_owned(),
        format!("/runs/{}", run.id),
        format!("/api/runs/{}", run.id),
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK, "GET {uri}");
        let body = body_string(res.into_body()).await;
        let value: serde_json::Value = serde_json::from_str(&body).unwrap();
        match value {
            serde_json::Value::Array(runs) => assert_eq!(runs.len(), 1),
            serde_json::Value::Object(snap) => {
                assert_eq!(snap.get("run").unwrap().get("id").unwrap(), &run.id);
                assert!(snap.get("lanes").unwrap().as_array().is_some());
                assert!(snap.get("ts").is_some());
            }
            other => panic!("unexpected JSON shape: {other}"),
        }
    }
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/healthz")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(body_string(res.into_body()).await, "ok");
}

#[tokio::test]
async fn api_post_run_creates_run_without_html_redirect() {
    let (app, store) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runs")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"brief":"api created run","n_lanes":4}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let body = body_string(res.into_body()).await;
    let value: serde_json::Value = serde_json::from_str(&body).unwrap();
    let run_id = value.get("run_id").unwrap().as_str().unwrap().to_owned();
    assert_eq!(value.get("n_lanes").unwrap(), &4);
    let run = store.get_run(&run_id).await.unwrap().unwrap();
    assert_eq!(run.brief, "api created run");
    assert_eq!(store.list_lanes(&run_id).await.unwrap().len(), 4);
}

/// Decision 9: the JSON API's explicit lane count flows through api.rs
/// validation ("exactly N lanes" as the split agent's constraint).
#[tokio::test]
async fn api_post_run_explicit_lane_count_creates_exactly_n_lanes() {
    let (app, store) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runs")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"brief":"api explicit","n_lanes":3}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::CREATED);
    let value: serde_json::Value =
        serde_json::from_str(&body_string(res.into_body()).await).unwrap();
    let run_id = value.get("run_id").unwrap().as_str().unwrap().to_owned();
    let lanes = store.list_lanes(&run_id).await.unwrap();
    assert_eq!(lanes.len(), 3, "exactly 3 lanes for lane_count=3");
    for lane in &lanes {
        let variant: serde_json::Value = serde_json::from_str(&lane.variant_json).unwrap();
        assert!(variant["impl_prompt"].as_str().is_some());
    }
}

/// R2-3#5: out-of-range lane counts are client errors (400 + JSON).
/// Decision 9: the explicit range is 1..=8 — a single lane is valid now.
#[tokio::test]
async fn api_post_run_rejects_bad_n_lanes_with_400_json() {
    let (app, store) = app().await;
    for n in [0usize, 9, 11] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/api/runs")
                    .header(header::CONTENT_TYPE, "application/json")
                    .body(Body::from(format!(
                        r#"{{"brief":"api brief","n_lanes":{n}}}"#
                    )))
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::BAD_REQUEST, "n_lanes={n}");
        let value: serde_json::Value =
            serde_json::from_str(&body_string(res.into_body()).await).unwrap();
        assert!(value.get("error").is_some(), "error field expected");
    }
    assert!(store.list_runs().await.unwrap().is_empty());
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runs")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(r#"{"brief":"solo","n_lanes":1}"#))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.status(),
        StatusCode::CREATED,
        "lane_count=1 must be valid"
    );
}

/// R2-3#5: briefs are capped at 4000 chars on both the API and the confirm.
#[tokio::test]
async fn api_and_confirm_reject_overlong_brief() {
    let (app, store) = app().await;
    let long = "x".repeat(4001);
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .method("POST")
                .uri("/api/runs")
                .header(header::CONTENT_TYPE, "application/json")
                .body(Body::from(format!(r#"{{"brief":"{}"}}"#, long)))
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    let res = post_run(&app, cases_json(2, &long)).await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);

    // Boundary: exactly 4000 chars is accepted.
    let ok = "x".repeat(4000);
    let res = post_run(&app, cases_json(2, &ok)).await;
    assert_eq!(res.status(), StatusCode::CREATED);
    assert_eq!(store.list_runs().await.unwrap().len(), 1);
}

/// R2-3#3: malformed run ids 404 on the lanes view and the API route.
#[tokio::test]
async fn invalid_run_id_is_404_on_gallery_and_api() {
    let (app, _) = app().await;
    let bad = "z".repeat(30); // right length class of chars, wrong length
    for uri in [
        format!("/{bad}"),
        format!("/api/runs/{bad}"),
        "/runs/x".to_owned(),
        format!("/{bad}/lanes"),
    ] {
        let res = app
            .clone()
            .oneshot(Request::builder().uri(&uri).body(Body::empty()).unwrap())
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::NOT_FOUND, "GET {uri}");
    }
}

/// R2-3#2: static assets keep their max-age; everything else stays no-store.
#[tokio::test]
async fn static_assets_keep_max_age_while_pages_no_store() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/static/island.css")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "max-age=300"
    );
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(
        res.headers().get(header::CACHE_CONTROL).unwrap(),
        "no-store, max-age=0"
    );
}
/// #26: full CSP snapshot (script-src, frame-ancestors, object-src,
/// X-Content-Type-Options) plus a negative test that raw inline script in lane
/// data is HTML-escaped, never emitted.
#[tokio::test]
async fn full_csp_snapshot_and_inline_script_escaped() {
    let (app, store) = app().await;
    let run = store
        .create_run("csp test", 3, 1_732_020_000_000)
        .await
        .unwrap();
    store.insert_lane(&run.id, 0, "{}").await.unwrap();
    store
        .set_lane_error(
            &run.id,
            0,
            "gate: <script>alert(1)</script> <img src=x onerror=alert(1)>",
        )
        .await
        .unwrap();

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}/lane/0", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);

    let csp = res
        .headers()
        .get(header::CONTENT_SECURITY_POLICY)
        .unwrap()
        .to_str()
        .unwrap()
        .to_owned();
    for directive in [
        "default-src 'self'",
        "script-src 'self'",
        "style-src 'self'",
        "connect-src 'self'",
        "form-action 'self'",
        "base-uri 'self'",
        "object-src 'none'",
        "frame-ancestors 'self'",
    ] {
        assert!(csp.contains(directive), "CSP missing `{directive}`: {csp}");
    }
    assert_eq!(
        res.headers()
            .get(header::X_CONTENT_TYPE_OPTIONS)
            .unwrap()
            .to_str()
            .unwrap(),
        "nosniff"
    );

    let html = body_string(res.into_body()).await;
    assert!(
        !html.contains("<script>alert(1)"),
        "raw inline script must not reach the HTML"
    );
    assert!(
        html.contains("&lt;script&gt;"),
        "escaped error text expected"
    );
    assert!(
        !html.contains("<img src=x"),
        "raw img tag must not reach the HTML"
    );
}

/// Review F15: the deployed surface round — empty-state placement, sample
/// chip labels, robots.txt, HSTS, Secure CSRF cookie.
#[tokio::test]
async fn runs_cards_empty_state_renders_outside_a_table() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("No runs yet"));
    assert!(
        !html.contains("<table"),
        "the card grid must not regress to a table: {html}"
    );
    assert!(
        !html.contains(r#"style=""#),
        "strict CSP: no inline styles: {html}"
    );
}

/// F27: the three terminal outcomes render as distinct badges — judged
/// (green), partial (amber/warning: some lanes validated, some failed), failed
/// (red) — in the card grid and the run page header.
#[tokio::test]
async fn status_badges_render_judged_partial_and_failed() {
    let (app, store) = app().await;
    let judged = store
        .create_run("judged run", 2, 1_732_020_000_000)
        .await
        .unwrap();
    let partial = store
        .create_run("partial run", 2, 1_732_020_000_001)
        .await
        .unwrap();
    let failed = store
        .create_run("failed run", 2, 1_732_020_000_002)
        .await
        .unwrap();
    store
        .finish_run(
            &judged.id,
            "judged",
            "winner card",
            0,
            None,
            1_732_020_999_000,
        )
        .await
        .unwrap();
    store
        .finish_run(
            &partial.id,
            "partial",
            "winner among survivors",
            0,
            None,
            1_732_020_999_000,
        )
        .await
        .unwrap();
    store.update_run_status(&failed.id, "failed").await.unwrap();

    let chip = |cls: &str, label: &str| format!(r#"<span class="chip {cls}">{label}</span>"#);

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/runs/cards")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(&chip("chip-warning", "partial")),
        "partial badge (amber) must render in the card grid: {html}"
    );
    assert!(html.contains(&chip("chip-success", "judged")));
    assert!(html.contains(&chip("chip-error", "failed")));

    // Run page header shows the partial badge too, and the verdict card data
    // (the judge DID run — there is a winner among the survivors).
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}", partial.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(&chip("chip-warning", "partial")),
        "partial badge (amber) must render on the run page: {html}"
    );
}

#[tokio::test]
async fn index_sample_chips_use_complete_short_labels() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(html.contains("Netscape homepage ×5 colors"));
    assert!(html.contains("Sprite marketing site (Svelte or React)"));
    assert!(html.contains("Pong or Tetris or Space Invaders"));
    assert!(
        !html.contains("&gt;..."),
        "chips must not be ellipsis-truncated"
    );
}

/// F28: the landing states the decomposition promise next to the sample
/// chips, in the standard helper-text styling (body text at /65 contrast).
#[tokio::test]
async fn index_helper_line_explains_or_and_count_splitting() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"splits "or"s and counts into parallel worker prompts"#));
    assert!(html.contains(r#"text-base-content/65"#));
}

#[tokio::test]
async fn index_meta_and_mobile_nav_present() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"<meta name="description""#));
    assert!(html.contains(r#"name="theme-color""#));
    assert!(html.contains("one prompt, N lanes, one winner"));
    // The header controls are visible at all widths (no `hidden sm:flex`).
    assert!(!html.contains("hidden sm:flex"));
}

/// F32: inline SVGs carry intrinsic width/height so a pre-CSS page switch
/// cannot flash the header star (or any icon) at its unscaled viewBox size.
#[test]
fn inline_svgs_declare_intrinsic_dimensions() {
    let dirs = [
        concat!(env!("CARGO_MANIFEST_DIR"), "/templates"),
        concat!(env!("CARGO_MANIFEST_DIR"), "/island/src"),
    ];
    for dir in dirs {
        for entry in std::fs::read_dir(dir).unwrap() {
            let path = entry.unwrap().path();
            if !path.is_file() {
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            for open_tag in source.split("<svg").skip(1) {
                let attrs = open_tag.split('>').next().unwrap();
                assert!(
                    attrs.contains("width=") && attrs.contains("height="),
                    "dimension-less inline SVG in {}: <svg{}",
                    path.display(),
                    attrs
                );
            }
        }
    }
}

#[tokio::test]
async fn header_logo_svg_is_intrinsically_sized() {
    let (app, store) = app().await;
    let run = store
        .create_run("header test", 2, 1_732_020_000_000)
        .await
        .unwrap();
    for uri in ["/".to_owned(), format!("/{}", run.id)] {
        let res = app
            .clone()
            .oneshot(
                Request::builder()
                    .uri(uri.clone())
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        let html = body_string(res.into_body()).await;
        assert!(
            html.contains(r#"width="20" height="20" viewBox="0 0 64 64""#),
            "header logo (jets formation) needs intrinsic dimensions on {uri}: {html}"
        );
    }
}

/// Decision 12: the gear button is the only nav chrome besides the logo.
#[tokio::test]
async fn header_carries_settings_gear_and_new_run() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"href="/settings""#), "gear present: {html}");
}

#[tokio::test]
async fn robots_txt_served() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/robots.txt")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert_eq!(
        res.headers().get(header::CONTENT_TYPE).unwrap(),
        "text/plain"
    );
    let body = body_string(res.into_body()).await;
    assert!(body.contains("User-agent: *"));
    assert!(body.contains("Allow: /"));
}

#[tokio::test]
async fn hsts_and_secure_csrf_cookie_set() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let hsts = res
        .headers()
        .get("strict-transport-security")
        .and_then(|v| v.to_str().ok())
        .unwrap_or_default()
        .to_owned();
    assert_eq!(hsts, "max-age=31536000; includeSubDomains");
    let cookie = res
        .headers()
        .get(header::SET_COOKIE)
        .and_then(|v| v.to_str().ok())
        .expect("form GET must set the squadron_csrf cookie")
        .to_owned();
    assert!(cookie.contains("Secure"), "cookie: {cookie}");
    assert!(cookie.contains("HttpOnly"), "cookie: {cookie}");
    assert!(cookie.contains("SameSite=Lax"), "cookie: {cookie}");
}

/// Track C: the lanes view shows the judge agreement chip with the operative
/// rung.
#[tokio::test]
async fn agreement_renders_on_the_lanes_view() {
    let (app, store) = app().await;
    let run = store.create_run("brief", 3, 100).await.unwrap();
    store
        .finish_run(&run.id, "judged", "Winner.", 0, Some(1.0), 200)
        .await
        .unwrap();
    store
        .set_run_judge_verdicts(
            &run.id,
            r#"[
            {"winner":0,"rung":"glm-5.3-flash+images"},
            {"winner":1,"rung":"glm-5.3-flash+images"},
            {"winner":1,"rung":"glm-5.3-flash+images"}
        ]"#,
        )
        .await
        .unwrap();

    let gallery = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/{}", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(gallery.status(), StatusCode::OK);
    let html = body_string(gallery.into_body()).await;
    assert!(
        html.contains("judge agreement 1/3 (glm-5.3-flash+images)"),
        "the lanes view must render the agreement chip with the rung: {html}"
    );
}

// ---------------------------------------------------------------------------
// Decision 7: the lane proxy — routes a browser request to the lane's
// registered 127.0.0.1:<port> server, starting it on demand.
// ---------------------------------------------------------------------------

/// Seed one lane with a folder copy and a persisted run_command that serves
/// the folder over HTTP (python3's stdlib server — honors neither a fixed
/// port nor much of anything, which is the point of the /proc scan).
async fn seed_lane_with_server(store: &Store, run_id: &str, dir: &std::path::Path) {
    store.insert_lane(run_id, 0, "{}").await.unwrap();
    store
        .start_impl(run_id, 0, Some(&dir.to_string_lossy()), "m", 0, 0)
        .await
        .unwrap();
    store.update_lane_state(run_id, 0, "done").await.unwrap();
    store
        .append_lane_event(
            run_id,
            0,
            store::now_ms(),
            "run_command",
            // Bind :0 explicitly: two tests may run concurrently and the
            // default port 8000 would collide (the /proc scan exists precisely
            // because no fixed port can be assumed).
            "python3 -m http.server 0",
        )
        .await
        .unwrap();
}

/// A GET through the proxy is served by the lane's own dev server, discovered
/// via the /proc port scan — no fixed port, no agent compliance.
#[tokio::test(flavor = "multi_thread")]
async fn lane_proxy_serves_the_lane_site_through_the_registered_port() {
    let (app, store, lanes) = app_with_lanes().await;
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("index.html"), "<h1>lane site</h1>").unwrap();
    let run = store
        .create_run("proxy test", 1, 1_732_020_000_000)
        .await
        .unwrap();
    seed_lane_with_server(&store, &run.id, dir.path()).await;

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/lane/{}/0/", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("lane site"), "proxied body: {html}");
    // The server registered with the manager (scan found the :0-bound port).
    let port = lanes
        .status_port(&run.id, 0)
        .await
        .expect("the lane server registered a port");
    assert!(port > 0);
    // impl_url now points at the real loopback port (validator/screenshot use).
    let lane = store.get_lane(&run.id, 0).await.unwrap().unwrap();
    assert_eq!(
        lane.impl_url.as_deref(),
        Some(format!("http://127.0.0.1:{port}/").as_str())
    );
}

/// The proxy starts a CULLED server on demand and the restart surfaces as a
/// `server` lane event (never silent) — links keep working via the stable
/// proxy path even though the port can change.
#[tokio::test(flavor = "multi_thread")]
async fn lane_proxy_restarts_a_culled_server_and_logs_the_event() {
    let (app, store, lanes) = app_with_lanes().await;
    let dir = tempfile::tempdir().unwrap();
    let run = store
        .create_run("restart test", 1, 1_732_020_000_000)
        .await
        .unwrap();
    seed_lane_with_server(&store, &run.id, dir.path()).await;

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/lane/{}/0/", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let first_port = lanes.status_port(&run.id, 0).await.unwrap();

    // Kill the lane's server process tree externally (viewer walked away,
    // machine rebooted — whatever): the registry entry goes stale.
    kill_lane_servers(dir.path());

    // The next proxy hit restarts on demand.
    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri(format!("/lane/{}/0/", run.id))
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK, "restart on demand works");
    let _second_port = lanes.status_port(&run.id, 0).await.unwrap();
    assert!(
        lanes.status_port(&run.id, 0).await.is_some(),
        "a fresh server is registered after the restart"
    );
    let _ = first_port;
    // The restart surfaced as a UI event.
    let events = store.list_lane_events(&run.id, 0).await.unwrap();
    let restarted = events
        .iter()
        .filter(|e| e.kind == "server" && e.payload.contains("RESTARTED"))
        .count();
    assert!(restarted >= 1, "restart must be a logged event: {events:?}");
}

/// Kill every http.server process whose cwd is `dir` (test-side scan; the
/// manager's own kill path is exercised by the lifecycle tests).
fn kill_lane_servers(dir: &std::path::Path) {
    for entry in std::fs::read_dir("/proc").unwrap().flatten() {
        let Ok(pid) = entry.file_name().to_string_lossy().parse::<u32>() else {
            continue;
        };
        let Ok(cmdline) = std::fs::read_to_string(format!("/proc/{pid}/cmdline")) else {
            continue;
        };
        if !cmdline.contains("http.server") {
            continue;
        }
        let Ok(cwd) = std::fs::read_link(format!("/proc/{pid}/cwd")) else {
            continue;
        };
        if cwd == dir {
            let _ = std::process::Command::new("kill")
                .arg("-9")
                .arg(pid.to_string())
                .output();
        }
    }
    // Give the sh wrapper (and the manager's /proc liveness check) a moment.
    std::thread::sleep(std::time::Duration::from_millis(300));
}
