#![allow(clippy::unwrap_used, clippy::expect_used, clippy::panic)] // test code: panics on failure are the assertion mechanism

//! The settings panel (UI decision 12, htmx): first-start home shows the
//! panel, saving writes the SQLite config keys (endpoint normalized to the
//! completions URL the machine client posts to), the gear button reopens it,
//! and test-connection probes /models with a 1-token-completion fallback.

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;

use axum::body::Body;
use axum::http::{header, Request, StatusCode};
use axum::routing::get;
use http_body_util::BodyExt;
use orchestrator::PipelineConfig;
use store::Store;
use tower::ServiceExt;

use squadron::{router, AppState};

const STATIC_DIR: &str = concat!(env!("CARGO_MANIFEST_DIR"), "/static");
const MOCK_CONNECT_INFO: SocketAddr =
    SocketAddr::new(std::net::IpAddr::V4(std::net::Ipv4Addr::LOCALHOST), 1234);

async fn app() -> (axum::Router, Store) {
    let store = Store::connect_in_memory().await.unwrap();
    store.migrate().await.unwrap();
    let state = AppState::new(store.clone(), PipelineConfig::default())
        .with_fixtures(true)
        .with_static_dir(PathBuf::from(STATIC_DIR))
        .without_pipeline();
    let app = router(Arc::new(state)).layer(axum::extract::connect_info::MockConnectInfo(
        MOCK_CONNECT_INFO,
    ));
    (app, store)
}

async fn body_string(body: Body) -> String {
    String::from_utf8(body.collect().await.unwrap().to_bytes().to_vec()).unwrap()
}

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
        .expect("settings GET must set the squadron_csrf cookie")
        .to_owned();
    cookie
        .strip_prefix("squadron_csrf=")
        .and_then(|rest| rest.split(';').next())
        .filter(|t| !t.is_empty())
        .expect("squadron_csrf cookie must carry a token")
        .to_owned()
}

fn form_body(fields: &[(&str, &str)]) -> String {
    fields
        .iter()
        .map(|(k, v)| format!("{k}={}", urlencoded(v)))
        .collect::<Vec<_>>()
        .join("&")
}

fn urlencoded(value: &str) -> String {
    value
        .bytes()
        .map(|b| match b {
            b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'_' | b'.' | b'~' => {
                (b as char).to_string()
            }
            _ => format!("%{b:02X}"),
        })
        .collect()
}

async fn post_form(
    app: &axum::Router,
    uri: &str,
    token: &str,
    fields: &[(&str, &str)],
) -> axum::http::Response<Body> {
    let mut all: Vec<(&str, &str)> = fields.to_vec();
    // A wrong-token case passes its own csrf_token field: don't overwrite it.
    if !fields.iter().any(|(k, _)| *k == "csrf_token") {
        all.push(("csrf_token", token));
    }
    let req = Request::builder()
        .method("POST")
        .uri(uri)
        .header(header::CONTENT_TYPE, "application/x-www-form-urlencoded")
        .header(header::COOKIE, format!("squadron_csrf={token}"))
        .body(Body::from(form_body(&all)))
        .unwrap();
    app.clone().oneshot(req).await.unwrap()
}

/// First start (no config in SQLite): the home page shows the settings form
/// instead of the launch form.
#[tokio::test]
async fn first_start_home_shows_the_settings_panel() {
    let (app, _) = app().await;
    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(
        html.contains(r#"name="base_url""#),
        "endpoint field present"
    );
    assert!(html.contains("name=\"api_key\""));
    assert!(html.contains(r#"name="model""#));
    assert!(html.contains(r#"name="validator_model""#));
    assert!(html.contains(r#"name="judge_models""#));
    assert!(
        html.contains("/settings/test"),
        "test-connection button wired"
    );
    assert!(!html.contains(r#"name="brief""#), "launch form replaced");
}

/// Once configured, the home page is back to the launch form and the header
/// gear button reopens the panel.
#[tokio::test]
async fn configured_home_has_the_gear_and_the_panel_is_prefilled() {
    let (app, store) = app().await;
    store
        .set_config("base_url", "https://api.example.com/v1/chat/completions")
        .await
        .unwrap();
    store.set_config("api_key", "sk-secret").await.unwrap();
    store.set_config("model", "impl-model").await.unwrap();
    store
        .set_config("validator_model", "val-model")
        .await
        .unwrap();
    store.set_config("judge_models", "a,b").await.unwrap();

    let res = app
        .clone()
        .oneshot(Request::builder().uri("/").body(Body::empty()).unwrap())
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(html.contains(r#"name="brief""#), "launch form back");
    assert!(html.contains(r#"href="/settings""#), "gear button present");
    assert!(
        !html.contains("sk-secret"),
        "the stored key is never rendered back"
    );

    let res = app
        .clone()
        .oneshot(
            Request::builder()
                .uri("/settings")
                .body(Body::empty())
                .unwrap(),
        )
        .await
        .unwrap();
    let html = body_string(res.into_body()).await;
    assert!(html.contains("value=\"https://api.example.com/v1/chat/completions\""));
    assert!(html.contains("value=\"impl-model\""));
    assert!(html.contains("value=\"val-model\""));
    assert!(html.contains("value=\"a,b\""));
    assert!(
        html.contains("leave blank to keep it"),
        "the key stays hidden on reopen"
    );
}

/// POST /settings persists every key; the endpoint URL is normalized to the
/// completions URL the machine client posts to.
#[tokio::test]
async fn save_settings_persists_the_profile_and_normalizes_the_url() {
    let (app, store) = app().await;
    let token = csrf_token_for(&app, "/settings").await;
    let res = post_form(
        &app,
        "/settings",
        &token,
        &[
            ("base_url", "https://api.example.com/v1"),
            ("api_key", "sk-new"),
            ("model", "impl-model"),
            ("validator_model", "val-model"),
            ("judge_models", " deepseek , glm , , "),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        res.headers()
            .get(header::LOCATION)
            .and_then(|v| v.to_str().ok()),
        Some("/")
    );
    assert_eq!(
        store.get_config("base_url").await.unwrap().as_deref(),
        Some("https://api.example.com/v1/chat/completions")
    );
    assert_eq!(
        store.get_config("api_key").await.unwrap().as_deref(),
        Some("sk-new")
    );
    assert_eq!(
        store.get_config("model").await.unwrap().as_deref(),
        Some("impl-model")
    );
    assert_eq!(
        store
            .get_config("validator_model")
            .await
            .unwrap()
            .as_deref(),
        Some("val-model")
    );
    assert_eq!(
        store.get_config("judge_models").await.unwrap().as_deref(),
        Some("deepseek,glm")
    );
}

/// A gear reopen edit (blank key) keeps the configured key; validation
/// failures re-render the panel with the message and persist nothing.
#[tokio::test]
async fn save_settings_keeps_the_key_on_reopen_and_validates() {
    let (app, store) = app().await;
    store
        .set_config("base_url", "https://api.example.com/v1/chat/completions")
        .await
        .unwrap();
    store.set_config("api_key", "sk-old").await.unwrap();
    let token = csrf_token_for(&app, "/settings").await;

    // Blank key on a configured profile: kept.
    let res = post_form(
        &app,
        "/settings",
        &token,
        &[
            ("base_url", "https://api.example.com/v2"),
            ("api_key", ""),
            ("model", "impl-2"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::SEE_OTHER);
    assert_eq!(
        store.get_config("api_key").await.unwrap().as_deref(),
        Some("sk-old")
    );
    assert_eq!(
        store.get_config("base_url").await.unwrap().as_deref(),
        Some("https://api.example.com/v2/chat/completions")
    );

    // Missing model: 400 + error, nothing persisted.
    let res = post_form(
        &app,
        "/settings",
        &token,
        &[("base_url", "https://api.example.com/v3"), ("api_key", "k")],
    )
    .await;
    assert_eq!(res.status(), StatusCode::BAD_REQUEST);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("implementer model is required"));
    assert_eq!(
        store.get_config("base_url").await.unwrap().as_deref(),
        Some("https://api.example.com/v2/chat/completions")
    );

    // Missing CSRF: fail closed.
    let res = post_form(
        &app,
        "/settings",
        &csrf_token_for(&app, "/settings").await,
        &[
            ("base_url", "https://api.example.com/v4"),
            ("api_key", "k"),
            ("model", "m"),
            ("csrf_token", "wrong"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::FORBIDDEN);
}

/// Test connection: /models success reports the model count; a /models miss
/// falls back to a 1-token completion.
#[tokio::test]
async fn test_connection_probes_models_then_the_completion_fallback() {
    // Stub with BOTH endpoints.
    let models_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let completion_hits = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let m_hits = models_hits.clone();
    let c_hits = completion_hits.clone();
    let router = axum::Router::new()
        .route(
            "/v1/models",
            get(move || {
                let hits = m_hits.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(serde_json::json!({"data": [{"id": "m1"}, {"id": "m2"}]}))
                }
            }),
        )
        .route(
            "/v2/models",
            get(move || async move { StatusCode::NOT_FOUND }),
        )
        .route(
            "/v2/chat/completions",
            axum::routing::post(move || {
                let hits = c_hits.clone();
                async move {
                    hits.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    axum::Json(serde_json::json!({"choices": [{"message": {"content": "!"}}]}))
                }
            }),
        );
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let (app, store) = app().await;
    let token = csrf_token_for(&app, "/settings").await;

    // /models path: count reported.
    let res = post_form(
        &app,
        "/settings/test",
        &token,
        &[
            ("base_url", &format!("http://127.0.0.1:{port}/v1")),
            ("api_key", "sk-test"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("test-ok"), "fragment: {html}");
    assert!(html.contains("connected: 2 models"), "fragment: {html}");
    assert_eq!(models_hits.load(std::sync::atomic::Ordering::SeqCst), 1);

    // /models 404 → the 1-token completion fallback succeeds; the base URL
    // gets /chat/completions appended by the normalizer.
    let res = post_form(
        &app,
        "/settings/test",
        &token,
        &[
            ("base_url", &format!("http://127.0.0.1:{port}/v2")),
            ("api_key", "sk-test"),
            ("model", "m"),
        ],
    )
    .await;
    assert_eq!(res.status(), StatusCode::OK);
    let html = body_string(res.into_body()).await;
    assert!(html.contains("test-ok"), "fragment: {html}");
    assert!(html.contains("1-token completion"), "fragment: {html}");
    assert_eq!(
        completion_hits.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the completion fallback ran"
    );
    let _ = store; // silence unused on some cfgs
}
