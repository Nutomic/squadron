#![allow(clippy::unwrap_used)] // test code: panics on failure are the assertion mechanism

use llm_gateway::{
    ChatMessage, ChatRequest, ChatResponse, MessageContent, ToolCall, ToolChoice, ToolChoiceMode,
    ToolDefinition,
};
use serde_json::{json, Value};

fn read_file_tool() -> ToolDefinition {
    ToolDefinition::function(
        "read_file",
        "Read a file",
        json!({
            "type": "object",
            "properties": {"path": {"type": "string"}},
            "required": ["path"],
            "additionalProperties": false
        }),
    )
}

fn tool_call_response(calls: Value, content: Option<&str>) -> Value {
    let mut message = json!({ "role": "assistant", "tool_calls": calls });
    message["content"] = match content {
        Some(text) => json!(text),
        None => Value::Null,
    };
    json!({
        "id": "chatcmpl-tools",
        "model": "test-model",
        "choices": [{
            "index": 0,
            "message": message,
            "finish_reason": "tool_calls"
        }],
        "usage": { "prompt_tokens": 10, "completion_tokens": 5, "total_tokens": 15 }
    })
}

#[test]
fn request_serializes_tools_and_tool_choice() {
    let request = ChatRequest::new("test-model")
        .system("loop system prompt")
        .user("do the thing")
        .tools_auto(vec![read_file_tool()]);
    let value = serde_json::to_value(&request).unwrap();
    assert_eq!(value["tools"][0]["type"], json!("function"));
    assert_eq!(value["tools"][0]["function"]["name"], json!("read_file"));
    assert_eq!(
        value["tools"][0]["function"]["parameters"]["required"],
        json!(["path"])
    );
    assert_eq!(value["tool_choice"], json!("auto"));

    let forced = ChatRequest::new("test-model")
        .tools(vec![read_file_tool()])
        .tool_choice(ToolChoice::force("read_file"));
    let value = serde_json::to_value(&forced).unwrap();
    assert_eq!(
        value["tool_choice"],
        json!({"type": "function", "function": {"name": "read_file"}})
    );

    let plain = ChatRequest::new("test-model");
    let value = serde_json::to_value(&plain).unwrap();
    assert!(value.get("tools").is_none());
    assert!(value.get("tool_choice").is_none());
}

#[test]
fn tool_message_carries_tool_call_id() {
    let message = ChatMessage::tool(r#"{"data":"hello"}"#, "call_1");
    let value = serde_json::to_value(&message).unwrap();
    assert_eq!(value["role"], json!("tool"));
    assert_eq!(value["tool_call_id"], json!("call_1"));
    assert_eq!(value["content"], json!(r#"{"data":"hello"}"#));
    assert!(value.get("tool_calls").is_none());

    let assistant = ChatMessage::assistant("plain text");
    let value = serde_json::to_value(&assistant).unwrap();
    assert!(value.get("tool_call_id").is_none());
    assert!(value.get("tool_calls").is_none());
}

#[test]
fn response_parses_tool_calls() {
    let body = tool_call_response(
        json!([{
            "id": "call_abc",
            "type": "function",
            "function": {"name": "read_file", "arguments": "{\"path\":\"a.txt\"}"}
        }]),
        None,
    );
    let response: ChatResponse = serde_json::from_value(body).unwrap();
    let calls = response.tool_calls();
    assert_eq!(calls.len(), 1);
    assert_eq!(calls[0].id, "call_abc");
    assert_eq!(calls[0].function.name, "read_file");
    assert_eq!(calls[0].function.arguments, "{\"path\":\"a.txt\"}");
    let args: Value = serde_json::from_str(&calls[0].function.arguments).unwrap();
    assert_eq!(args["path"], json!("a.txt"));
    assert!(response.text().is_none());
    assert!(response.has_output());

    // Assistant tool-call messages round-trip through ChatMessage so the
    // follow-up request can echo the call back with tool results.
    let message = &response.choices[0].message;
    let value = serde_json::to_value(message).unwrap();
    assert_eq!(value["tool_calls"][0]["id"], json!("call_abc"));
    assert_eq!(value["content"], Value::Null);
}

#[test]
fn response_content_defaults_when_missing() {
    let body = json!({
        "choices": [{
            "index": 0,
            "message": {
                "role": "assistant",
                "tool_calls": [{
                    "id": "call_1",
                    "function": {"name": "finish", "arguments": "{\"summary\":\"done\"}"}
                }]
            },
            "finish_reason": "tool_calls"
        }]
    });
    let response: ChatResponse = serde_json::from_value(body).unwrap();
    assert_eq!(response.choices[0].message.content, MessageContent::Absent);
    assert!(response.has_output());
}

#[test]
fn content_null_parses_into_absent() {
    let message: ChatMessage =
        serde_json::from_value(json!({"role": "assistant", "content": null})).unwrap();
    assert_eq!(message.content, MessageContent::Absent);
    assert_eq!(message.content.text(), "");
}

#[test]
fn empty_output_detection() {
    let empty = ChatResponse {
        id: None,
        model: None,
        choices: vec![llm_gateway::Choice {
            index: 0,
            message: ChatMessage::assistant(""),
            finish_reason: Some("stop".into()),
        }],
        usage: None,
    };
    assert!(!empty.has_output());

    let text_only = ChatResponse {
        id: None,
        model: None,
        choices: vec![llm_gateway::Choice {
            index: 0,
            message: ChatMessage::assistant("final answer"),
            finish_reason: Some("stop".into()),
        }],
        usage: None,
    };
    assert!(text_only.has_output());

    let calls_only = ChatResponse {
        id: None,
        model: None,
        choices: vec![llm_gateway::Choice {
            index: 0,
            message: ChatMessage {
                role: "assistant".into(),
                content: MessageContent::Absent,
                tool_calls: Some(vec![ToolCall {
                    id: "call_1".into(),
                    kind: None,
                    function: llm_gateway::ToolFunction {
                        name: "finish".into(),
                        arguments: "{}".into(),
                    },
                }]),
                tool_call_id: None,
            },
            finish_reason: Some("tool_calls".into()),
        }],
        usage: None,
    };
    assert!(calls_only.has_output());
}

#[test]
fn tool_choice_mode_variants_serialize() {
    assert_eq!(
        serde_json::to_value(ToolChoiceMode::Required).unwrap(),
        json!("required")
    );
    assert_eq!(
        serde_json::to_value(ToolChoice::Mode(ToolChoiceMode::None)).unwrap(),
        json!("none")
    );
}
