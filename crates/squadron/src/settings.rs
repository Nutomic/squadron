//! The settings panel (UI decision 12, htmx — no SSE).
//!
//! First start (no `base_url` in the SQLite `config` table): the home page
//! renders this panel instead of the launch form. A gear button in the page
//! header reopens it at any time. Saving writes the global profile keys
//! (`base_url`, `api_key`, `model`, `validator_model`, optional
//! `judge_models`) through the store's config table; the pipeline context
//! re-reads them per run, so a save applies without a restart.
//!
//! `base_url` is stored as the FULL chat-completions URL (the machine client
//! posts to the configured URL directly — the dialog-flow precedent). The
//! form accepts either a base URL or a completions URL; `/chat/completions`
//! is appended when missing. Test connection probes the endpoint's
//! `/models` first and falls back to a 1-token completion (plan Defaults 1:
//! no pre-probe bookkeeping beyond the button's own call).

use askama::Template;
use axum::extract::State;
use axum::http::{HeaderMap, StatusCode};
use axum::response::{Html as HtmlResponse, IntoResponse, Response};
use serde::Deserialize;

use crate::csrf;
use crate::state::AppState;

const CONFIG_BASE_URL: &str = "base_url";
const CONFIG_API_KEY: &str = "api_key";
const CONFIG_MODEL: &str = "model";
const CONFIG_VALIDATOR_MODEL: &str = "validator_model";
const CONFIG_JUDGE_MODELS: &str = "judge_models";

/// The probe's wall-clock budget (the button must feel snappy).
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(10);
/// Bounded error text for the test-result fragment (agent-derived-DATA rule).
const PROBE_MESSAGE_CAP: usize = 200;

#[derive(Template)]
#[template(path = "settings.html")]
pub struct SettingsTemplate {
    /// First start: the home page renders the panel with the welcome copy
    /// instead of the launch form (gear reopen keeps the neutral copy).
    pub first_start: bool,
    pub base_url: String,
    /// The stored key is a secret: it is never echoed back — the form shows
    /// a blank password field and the copy says "configured" when set.
    pub api_key_set: bool,
    pub model: String,
    pub validator_model: String,
    pub judge_models: String,
    pub csrf_token: String,
    pub has_error: bool,
    pub error: String,
}

/// True when the stored config has a `base_url` (the "configured" signal for
/// the first-start home-page switch).
pub async fn has_endpoint(store: &store::Store) -> bool {
    store
        .get_config(CONFIG_BASE_URL)
        .await
        .ok()
        .flatten()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// Build the template from the stored config (prefill for the gear reopen;
/// blanks for the first start). `first_start` only switches the page copy.
async fn template_for(
    state: &AppState,
    first_start: bool,
    error: Option<String>,
) -> SettingsTemplate {
    let all = state.store.get_all_config().await.unwrap_or_default();
    let stored = |key: &str| -> Option<String> {
        all.get(key)
            .map(|v| v.trim().to_owned())
            .filter(|v| !v.is_empty())
    };
    let (has_error, error) = match error {
        Some(message) => (true, message),
        None => (false, String::new()),
    };
    SettingsTemplate {
        first_start,
        base_url: stored(CONFIG_BASE_URL).unwrap_or_default(),
        api_key_set: stored(CONFIG_API_KEY).is_some(),
        model: stored(CONFIG_MODEL).unwrap_or_else(|| llm_gateway::IMPLEMENTER_MODEL.to_owned()),
        validator_model: stored(CONFIG_VALIDATOR_MODEL)
            .unwrap_or_else(|| llm_gateway::VALIDATOR_MODEL.to_owned()),
        judge_models: stored(CONFIG_JUDGE_MODELS).unwrap_or_default(),
        csrf_token: csrf::new_token(),
        has_error,
        error,
    }
}

/// Render the panel (and set the CSRF cookie) — shared by GET /settings, the
/// first-start home page, and validation-error re-renders. An error render
/// carries 400 so clients (and tests) see the validation failure, while the
/// page itself still shows the form with the message.
async fn render(state: &AppState, first_start: bool, error: Option<String>) -> Response {
    let tpl = template_for(state, first_start, error).await;
    let status = if tpl.has_error {
        StatusCode::BAD_REQUEST
    } else {
        StatusCode::OK
    };
    let mut res = (status, HtmlResponse(tpl.render().unwrap_or_default())).into_response();
    let (name, value) = csrf::set_cookie_header(&tpl.csrf_token);
    res.headers_mut().insert(name, value);
    res
}

/// GET /settings — the gear button's target.
pub async fn settings_page(State(state): State<crate::web::SharedState>) -> Response {
    render(&state, false, None).await
}

/// The first-start home page (no `base_url` configured): the settings panel
/// with the welcome copy replaces the launch form.
pub async fn first_start_page(state: &AppState) -> Response {
    render(state, true, None).await
}

/// The form's fields (urlencoded). Everything optional so a partial submit
/// can be validated server-side instead of failing the extractor.
#[derive(Deserialize)]
pub struct SettingsForm {
    pub csrf_token: Option<String>,
    pub base_url: Option<String>,
    pub api_key: Option<String>,
    pub model: Option<String>,
    pub validator_model: Option<String>,
    pub judge_models: Option<String>,
}

/// POST /settings — validate and persist the global profile. The endpoint
/// URL and implementer model are required; the API key is required unless
/// one is already configured (gear reopen: a model-only edit keeps the key).
pub async fn save_settings(
    State(state): State<crate::web::SharedState>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<SettingsForm>,
) -> Response {
    if !csrf::check(&headers, form.csrf_token.as_deref()) {
        return (StatusCode::FORBIDDEN, "invalid or missing CSRF token").into_response();
    }
    let Some(raw_base_url) = form
        .base_url
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    else {
        return render(&state, false, Some("endpoint URL is required".to_owned())).await;
    };
    if !(raw_base_url.starts_with("http://") || raw_base_url.starts_with("https://")) {
        return render(
            &state,
            false,
            Some("endpoint URL must start with http:// or https://".to_owned()),
        )
        .await;
    }
    let Some(model) = form
        .model
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    else {
        return render(
            &state,
            false,
            Some("implementer model is required".to_owned()),
        )
        .await;
    };
    let new_key = form
        .api_key
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    if new_key.is_none() && !configured_api_key(&state).await {
        return render(&state, false, Some("API key is required".to_owned())).await;
    }
    let completions = normalize_completions_url(&raw_base_url);
    if let Err(e) = state.store.set_config(CONFIG_BASE_URL, &completions).await {
        return render(&state, false, Some(format!("config save failed: {e}"))).await;
    }
    if let Some(key) = new_key {
        if let Err(e) = state.store.set_config(CONFIG_API_KEY, &key).await {
            return render(&state, false, Some(format!("config save failed: {e}"))).await;
        }
    }
    if let Err(e) = state.store.set_config(CONFIG_MODEL, &model).await {
        return render(&state, false, Some(format!("config save failed: {e}"))).await;
    }
    if let Some(vm) = form
        .validator_model
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        if let Err(e) = state.store.set_config(CONFIG_VALIDATOR_MODEL, &vm).await {
            return render(&state, false, Some(format!("config save failed: {e}"))).await;
        }
    }
    if let Some(judges) = form.judge_models.as_deref() {
        let list = judge_models_normalized(judges);
        if let Err(e) = state.store.set_config(CONFIG_JUDGE_MODELS, &list).await {
            return render(&state, false, Some(format!("config save failed: {e}"))).await;
        }
    }
    // Full page navigation after the POST: back to the (now configured) home.
    axum::response::Redirect::to("/").into_response()
}

async fn configured_api_key(state: &AppState) -> bool {
    state
        .store
        .get_config(CONFIG_API_KEY)
        .await
        .ok()
        .flatten()
        .map(|v| !v.trim().is_empty())
        .unwrap_or(false)
}

/// POST /settings/test — probe the FORM's endpoint (not the saved config: the
/// user tests before saving). Falls back to the stored endpoint for blank
/// fields (gear reopen with only the key untouched). The result is a small
/// HTML fragment for the `#settings-test-result` htmx target.
pub async fn test_connection(
    State(state): State<crate::web::SharedState>,
    headers: HeaderMap,
    axum::Form(form): axum::Form<SettingsForm>,
) -> Response {
    if !csrf::check(&headers, form.csrf_token.as_deref()) {
        return (
            StatusCode::FORBIDDEN,
            HtmlResponse(test_fragment(false, "invalid or missing CSRF token")),
        )
            .into_response();
    }
    // Blank form field and absent field both fall back to the stored config
    // (gear reopen: probe the saved endpoint without retyping it).
    let form_url = form
        .base_url
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty());
    let raw_base_url = match form_url {
        Some(url) => url,
        None => {
            let Some(stored) = stored_config(&state.store, CONFIG_BASE_URL).await else {
                return HtmlResponse(test_fragment(false, "endpoint URL is required"))
                    .into_response();
            };
            stored
        }
    };
    if !(raw_base_url.starts_with("http://") || raw_base_url.starts_with("https://")) {
        return HtmlResponse(test_fragment(
            false,
            "endpoint URL must start with http:// or https://",
        ))
        .into_response();
    }
    let api_key = match form
        .api_key
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        Some(key) => Some(key),
        None => stored_config(&state.store, CONFIG_API_KEY).await,
    };
    let model = match form
        .model
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
    {
        Some(model) => Some(model),
        None => stored_config(&state.store, CONFIG_MODEL).await,
    };
    let completions = normalize_completions_url(&raw_base_url);
    let probe = probe_endpoint(&completions, api_key.as_deref(), model.as_deref()).await;
    HtmlResponse(test_fragment(probe.0, &probe.1)).into_response()
}

/// One endpoint probe: `/models` first, then a 1-token completion fallback
/// when `/models` is missing (404) or unreachable (connection error). Returns
/// (ok, bounded message). The API key never appears in a message.
async fn probe_endpoint(
    completions_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
) -> (bool, String) {
    let base = completions_url
        .strip_suffix("/chat/completions")
        .unwrap_or(completions_url);
    let http = match reqwest::Client::builder().timeout(PROBE_TIMEOUT).build() {
        Ok(client) => client,
        Err(e) => return (false, bounded_message(&format!("http client: {e}"))),
    };
    let mut request = http.get(format!("{base}/models"));
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            let count = response
                .json::<serde_json::Value>()
                .await
                .ok()
                .and_then(|v| {
                    v.get("data")
                        .and_then(|d| d.as_array())
                        .map(|arr| arr.len())
                });
            match count {
                Some(n) => (true, format!("connected: {n} models")),
                None => (true, "connected".to_owned()),
            }
        }
        Ok(response) if response.status() == reqwest::StatusCode::NOT_FOUND => {
            // No /models endpoint: the 1-token completion is the fallback.
            probe_completion(&http, completions_url, api_key, model).await
        }
        Ok(response) => (
            false,
            bounded_message(&format!("endpoint responded {}", response.status())),
        ),
        Err(_) => {
            // Connection-level failure on the GET: the endpoint may reject
            // GETs while accepting POSTs — try the completion probe and use
            // ITS verdict.
            probe_completion(&http, completions_url, api_key, model).await
        }
    }
}

/// The 1-token completion fallback probe.
async fn probe_completion(
    http: &reqwest::Client,
    completions_url: &str,
    api_key: Option<&str>,
    model: Option<&str>,
) -> (bool, String) {
    let mut body = serde_json::json!({
        "messages": [{"role": "user", "content": "ping"}],
        "max_tokens": 1,
    });
    if let Some(model) = model {
        body["model"] = serde_json::json!(model);
    }
    let mut request = http
        .post(completions_url)
        .timeout(PROBE_TIMEOUT)
        .json(&body);
    if let Some(key) = api_key {
        request = request.bearer_auth(key);
    }
    match request.send().await {
        Ok(response) if response.status().is_success() => {
            (true, "connected (1-token completion)".to_owned())
        }
        Ok(response) => {
            let status = response.status();
            let text = response.text().await.unwrap_or_default();
            let detail = one_line(&text, PROBE_MESSAGE_CAP);
            (
                false,
                bounded_message(&format!("completion probe responded {status}: {detail}")),
            )
        }
        Err(e) => (false, bounded_message(&format!("connection failed: {e}"))),
    }
}

/// The stored `base_url` is the full completions URL (the machine client
/// posts to it directly); accept either shape in the form.
pub fn normalize_completions_url(raw: &str) -> String {
    let trimmed = raw.trim().trim_end_matches('/');
    if trimmed.ends_with("/chat/completions") {
        trimmed.to_owned()
    } else {
        format!("{trimmed}/chat/completions")
    }
}

/// Judge models: trim, drop empties, rejoin as a clean comma list.
pub fn judge_models_normalized(raw: &str) -> String {
    raw.split(',')
        .map(|m| m.trim())
        .filter(|m| !m.is_empty())
        .collect::<Vec<_>>()
        .join(",")
}

fn bounded_message(message: &str) -> String {
    one_line(message, PROBE_MESSAGE_CAP)
}

/// One stored config key, trimmed and None when blank.
async fn stored_config(store: &store::Store, key: &str) -> Option<String> {
    store
        .get_config(key)
        .await
        .ok()
        .flatten()
        .map(|v| v.trim().to_owned())
        .filter(|v| !v.is_empty())
}

/// Bounded, single-line probe message: control characters flattened, length
/// capped (probe responses are untrusted DATA).
fn one_line(text: &str, cap: usize) -> String {
    let flattened: String = text
        .chars()
        .map(|c| if c.is_control() { ' ' } else { c })
        .collect();
    flattened.chars().take(cap).collect()
}

/// The fragment the test button swaps into `#settings-test-result`. No
/// inline styles (strict CSP): state is carried by classes from island.css.
fn test_fragment(ok: bool, message: &str) -> String {
    if ok {
        format!("<span class=\"test-ok\">{}</span>", askama_escape(message))
    } else {
        format!(
            "<span class=\"test-fail\">{}</span>",
            askama_escape(message)
        )
    }
}

/// HTML-escape for the hand-built fragment (same rule as Askama templates:
/// agent-derived text is always escaped).
fn askama_escape(text: &str) -> String {
    text.replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;")
        .replace('"', "&#34;")
}

#[cfg(test)]
mod tests {
    #![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

    use super::*;

    #[test]
    fn completions_url_is_appended_when_missing() {
        assert_eq!(
            normalize_completions_url("https://api.example.com/v1"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_completions_url("https://api.example.com/v1/"),
            "https://api.example.com/v1/chat/completions"
        );
        assert_eq!(
            normalize_completions_url("http://127.0.0.1:1/chat/completions"),
            "http://127.0.0.1:1/chat/completions"
        );
    }

    #[test]
    fn judge_models_list_is_trimmed_and_deduplicated_of_blanks() {
        assert_eq!(judge_models_normalized(" a , b,,  c "), "a,b,c");
        assert_eq!(judge_models_normalized(",,"), "");
        assert_eq!(judge_models_normalized(""), "");
    }

    #[test]
    fn test_fragment_escapes_html() {
        let fragment = test_fragment(false, "<script>alert(1)</script>");
        assert!(fragment.contains("&lt;script&gt;"));
        assert!(!fragment.contains("<script>"));
    }
}
