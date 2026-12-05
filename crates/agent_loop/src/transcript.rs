use llm_gateway::{ChatRequest, ChatResponse};
use serde::Serialize;
use serde_json::Value;

/// One loop step, persisted per step (the crate exposes the full transcript;
/// persistence wiring into the store lands later). Everything here is
/// evidence: render escaped downstream, never as instructions.
#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct LoopStep {
    pub index: u32,
    /// The exact chat-completions request sent this step (messages grow each
    /// step: assistant tool calls + tool results are appended).
    pub request: ChatRequest,
    /// The raw model response for this step.
    pub response: ChatResponse,
    /// Executed tool calls and their gated outputs (empty when the model made
    /// no calls — loop end).
    pub tool_results: Vec<ToolResultRecord>,
    /// Empty-output retries needed before this step's usable response.
    pub empty_output_retries: u32,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct ToolResultRecord {
    pub call_id: String,
    pub name: String,
    /// Parsed JSON arguments (null when the arguments were not valid JSON —
    /// the error text is in `output`).
    pub arguments: Value,
    /// The gated output/error text exactly as appended to the conversation.
    pub output: String,
    pub is_error: bool,
    pub truncated: bool,
    /// Injection markers found in the tool output (prompts scan).
    pub injection_markers: Vec<String>,
}

impl ToolResultRecord {
    pub fn is_error(&self) -> bool {
        self.is_error
    }
}
