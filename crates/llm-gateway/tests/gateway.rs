#![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::extract::Json;
use axum::http::HeaderMap;
use axum::routing::post;
use axum::Router;
use llm_gateway::{
    machine_session_id, parse_allowance, ChatMessage, ChatRequest, ContentPart, LlmError,
    MachineLlmClient, MessageContent, DIVERSITY_MODEL, JUDGE_MODEL, SESSION_HEADER, USER_AGENT,
};
use serde_json::{json, Value};

#[derive(Clone, Default)]
struct Capture {
    headers: Arc<Mutex<Vec<(String, String)>>>,
    bodies: Arc<Mutex<Vec<Value>>>,
    attempts: Arc<AtomicUsize>,
}

impl Capture {
    fn record(&self, headers: &HeaderMap, body: &Value) {
        let mut h = self.headers.lock().unwrap();
        h.clear();
        for (name, value) in headers {
            h.push((
                name.as_str().to_owned(),
                value.to_str().unwrap_or_default().to_owned(),
            ));
        }
        self.bodies.lock().unwrap().push(body.clone());
        self.attempts.fetch_add(1, Ordering::SeqCst);
    }

    fn header(&self, name: &str) -> Option<String> {
        self.headers
            .lock()
            .unwrap()
            .iter()
            .find(|(key, _)| key.eq_ignore_ascii_case(name))
            .map(|(_, value)| value.clone())
    }

    fn attempts(&self) -> usize {
        self.attempts.load(Ordering::SeqCst)
    }
}

fn response(content: &str, allowance: Value) -> Value {
    json!({
        "id": "chatcmpl-test",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": { "role": "assistant", "content": content },
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": 3, "completion_tokens": 4, "total_tokens": 7,
                   "opencode": { "allowance": allowance } }
    })
}

async fn serve(router: Router) -> u16 {
    let listener = tokio::net::TcpListener::bind(("127.0.0.1", 0))
        .await
        .unwrap();
    let port = listener.local_addr().unwrap().port();
    tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });
    port
}

#[tokio::test]
async fn machine_client_sends_key_and_user_agent_and_parses_cost() {
    let capture = Capture::default();
    let seen = capture.clone();
    let router = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.record(&headers, &body);
                Json(response("{\"ok\":true}", json!(0.0456)))
            }
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key-not-a-secret",
        format!("http://127.0.0.1:{port}/chat/completions"),
    );
    let request = ChatRequest::new(DIVERSITY_MODEL)
        .system("system prompt")
        .user("user prompt");
    let result = client.chat(&request).await.unwrap();
    assert_eq!(result.text().as_deref(), Some("{\"ok\":true}"));
    assert_eq!(result.cost_usd(), Some(0.0456));
    assert_eq!(
        capture.header("authorization").as_deref(),
        Some("Bearer test-key-not-a-secret")
    );
    assert_eq!(capture.header("user-agent").as_deref(), Some(USER_AGENT));
    let body = &capture.bodies.lock().unwrap()[0];
    assert_eq!(body["model"], json!(DIVERSITY_MODEL));
    assert_eq!(body["messages"][0]["role"], json!("system"));
    assert_eq!(body["messages"][1]["content"], json!("user prompt"));
    assert_eq!(body["reasoning_effort"], json!("low"));
    assert_eq!(capture.attempts(), 1);
}

#[tokio::test]
async fn machine_client_sends_stable_session_header() {
    // F12: the opencode-go endpoint 400s with MissingSessionID without
    // x-opencode-session; machine-side calls (judge + diversity) must carry a
    // stable per-run id (machine_session_id(run_id)) on every request.
    let capture = Capture::default();
    let seen = capture.clone();
    let router = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.record(&headers, &body);
                Json(response("ok", json!(0.0)))
            }
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key",
        format!("http://127.0.0.1:{port}/chat/completions"),
    );
    let session = machine_session_id("lqwrB_5ETGGs3LyoiVQHWA");
    // Per-call session (judge path).
    client
        .chat_with_session(&ChatRequest::new("model").user("hi"), &session)
        .await
        .unwrap();
    assert_eq!(
        capture.header(SESSION_HEADER).as_deref(),
        Some(session.as_str())
    );
    // Client-level session (builder) — same stable id on the next call.
    let client = client.with_session(session.clone());
    assert_eq!(client.session_id(), Some(session.as_str()));
    client
        .chat(&ChatRequest::new("model").user("hi again"))
        .await
        .unwrap();
    assert_eq!(
        capture.header(SESSION_HEADER).as_deref(),
        Some(session.as_str())
    );
    // machine_session_id is stable and header-friendly for mixed-case run ids.
    assert_eq!(session, "squadron-lqwrB_5ETGGs3LyoiVQHWA");
    let cleaned = machine_session_id("weird/id with.chars");
    assert_eq!(cleaned, "squadron-weird-id-with-chars");
}

#[tokio::test]
async fn machine_client_without_session_omits_the_header() {
    let capture = Capture::default();
    let seen = capture.clone();
    let router = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.record(&headers, &body);
                Json(response("ok", json!(0.0)))
            }
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key",
        format!("http://127.0.0.1:{port}/chat/completions"),
    );
    client
        .chat(&ChatRequest::new("model").user("hi"))
        .await
        .unwrap();
    assert!(capture.header(SESSION_HEADER).is_none());
}

#[tokio::test]
async fn transient_http_failure_is_retried_once() {
    let capture = Capture::default();
    let seen = capture.clone();
    let router = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.record(&headers, &body);
                if seen.attempts() == 1 {
                    (
                        axum::http::StatusCode::TOO_MANY_REQUESTS,
                        Json(json!({"error":"busy"})),
                    )
                } else {
                    (
                        axum::http::StatusCode::OK,
                        Json(response("ok", json!(0.001))),
                    )
                }
            }
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key",
        format!("http://127.0.0.1:{port}/chat/completions"),
    );
    let result = client
        .chat(&ChatRequest::new("model").user("hi"))
        .await
        .unwrap();
    assert_eq!(result.text().as_deref(), Some("ok"));
    assert_eq!(capture.attempts(), 2);
}

#[tokio::test]
async fn permanent_http_failure_is_not_retried() {
    let capture = Capture::default();
    let seen = capture.clone();
    let router = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.record(&headers, &body);
                (
                    axum::http::StatusCode::BAD_REQUEST,
                    Json(json!({"error":"bad request"})),
                )
            }
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key",
        format!("http://127.0.0.1:{port}/chat/completions"),
    );
    let error = client
        .chat(&ChatRequest::new("model").user("hi"))
        .await
        .unwrap_err();
    assert!(
        matches!(error, LlmError::Http { status: 400, .. }),
        "{error:?}"
    );
    assert_eq!(capture.attempts(), 1);
}

#[tokio::test]
async fn timeout_is_retried_then_reported() {
    let capture = Capture::default();
    let seen = capture.clone();
    let router = Router::new().route(
        "/chat/completions",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let seen = seen.clone();
            async move {
                seen.record(&headers, &body);
                tokio::time::sleep(Duration::from_millis(900)).await;
                Json(response("late", json!(0.0)))
            }
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key",
        format!("http://127.0.0.1:{port}/chat/completions"),
    )
    // Wide margins (known flake: 30ms/250ms failed ~1 in 4 under load — the
    // response raced the client timeout between attempts). Semantics kept:
    // the first attempt times out, one retry happens, the timeout is then
    // reported instead of silently swallowed.
    .with_timeout(Duration::from_millis(250));
    let error = client
        .chat(&ChatRequest::new("model").user("hi"))
        .await
        .unwrap_err();
    assert!(matches!(error, LlmError::Timeout(_)), "{error:?}");
    assert_eq!(capture.attempts(), 2);
}

#[tokio::test]
async fn works_against_a_plain_openai_compatible_stub() {
    let router = Router::new().route(
        "/v1/chat/completions",
        post(|| async {
            Json(json!({
                "choices": [{"index": 0, "message": {"role": "assistant", "content": "{\"ok\":true}"}, "finish_reason": "stop"}],
                "usage": {"opencode": {"allowance": 0.0123}}
            }))
        }),
    );
    let port = serve(router).await;
    let client = MachineLlmClient::new(
        "test-key",
        format!("http://127.0.0.1:{port}/v1/chat/completions"),
    );
    let result = client
        .chat(&ChatRequest::new("model").user("hi"))
        .await
        .unwrap();
    assert_eq!(result.text().as_deref(), Some("{\"ok\":true}"));
    assert_eq!(result.cost_usd(), Some(0.0123));
}

#[test]
fn allowance_parsing_handles_shapes() {
    assert_eq!(parse_allowance(&json!(0.25)), Some(0.25));
    assert_eq!(parse_allowance(&json!("0.75")), Some(0.75));
    assert_eq!(parse_allowance(&json!({"usd": 1.5})), Some(1.5));
    assert_eq!(
        parse_allowance(&json!({"cost": {"amount": 2.5}})),
        Some(2.5)
    );
    assert_eq!(parse_allowance(&Value::Null), None);
}

#[test]
fn image_parts_serialize_for_judge() {
    let request = ChatRequest::new(JUDGE_MODEL).message(ChatMessage::new(
        "user",
        MessageContent::Parts(vec![
            ContentPart::text("rank these"),
            ContentPart::image("data:image/png;base64,AAAA"),
        ]),
    ));
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(
        value["messages"][0]["content"][1]["type"],
        json!("image_url")
    );
    assert_eq!(
        value["messages"][0]["content"][1]["image_url"]["url"],
        json!("data:image/png;base64,AAAA")
    );
}
