#![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};

use axum::extract::Json;
use axum::routing::post;
use axum::Router;
use serde_json::Value;

/// Scripted OpenAI-compatible stub inference server. Pops one canned response
/// per request; when the script is exhausted, the last response repeats (used
/// for bound tests). Records every request body for golden assertions.
#[derive(Clone, Default)]
pub struct Stub {
    requests: Arc<Mutex<Vec<Value>>>,
    responses: Arc<Mutex<VecDeque<Value>>>,
    last: Arc<Mutex<Option<Value>>>,
}

impl Stub {
    pub fn new(responses: Vec<Value>) -> Self {
        Self {
            requests: Arc::new(Mutex::new(Vec::new())),
            responses: Arc::new(Mutex::new(responses.into())),
            last: Arc::new(Mutex::new(None)),
        }
    }

    /// Bind on 127.0.0.1:0, serve in the background, return the port.
    pub async fn serve(&self) -> u16 {
        let stub = self.clone();
        let router = Router::new().route(
            "/chat/completions",
            post(move |Json(body): Json<Value>| {
                let stub = stub.clone();
                async move {
                    stub.requests.lock().unwrap().push(body.clone());
                    let response = {
                        let mut queue = stub.responses.lock().unwrap();
                        match queue.pop_front() {
                            Some(response) => response,
                            None => stub.last.lock().unwrap().clone().unwrap_or(Value::Null),
                        }
                    };
                    *stub.last.lock().unwrap() = Some(response.clone());
                    Json(response)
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
        port
    }

    pub fn requests(&self) -> Vec<Value> {
        self.requests.lock().unwrap().clone()
    }

    pub fn request_count(&self) -> usize {
        self.requests.lock().unwrap().len()
    }
}

pub fn tool_call(id: &str, name: &str, arguments: &str, total_tokens: u64) -> Value {
    serde_json::json!({
        "id": "chatcmpl-stub",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "content": null,
                "tool_calls": [{
                    "id": id,
                    "type": "function",
                    "function": {"name": name, "arguments": arguments}
                }]
            },
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": total_tokens / 2, "completion_tokens": total_tokens / 2, "total_tokens": total_tokens }
    })
}

pub fn text_response(text: &str, total_tokens: u64) -> Value {
    serde_json::json!({
        "id": "chatcmpl-stub",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": text},
            "finish_reason": "stop"
        }],
        "usage": { "prompt_tokens": total_tokens / 2, "completion_tokens": total_tokens / 2, "total_tokens": total_tokens }
    })
}

pub fn empty_response() -> Value {
    serde_json::json!({
        "id": "chatcmpl-stub",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": {"role": "assistant", "content": ""},
            "finish_reason": "stop"
        }]
    })
}
