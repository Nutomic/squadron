use std::time::Duration;

use llm_gateway::{ChatMessage, ChatRequest, ChatResponse, ToolCall, ToolChoice, ToolChoiceMode};
use serde_json::Value;
use thiserror::Error;
use tokio::time::sleep;
use tracing::warn;

use crate::client::Inference;
use crate::tools::{gate_tool_output, ToolHandler, ToolOutput, FINISH_TOOL};

use crate::transcript::{LoopStep, ToolResultRecord};

/// Numeric bounds per lane run (Defaults 6): 40 steps / 200k tokens.
pub const MAX_STEPS: u32 = 40;
pub const MAX_TOKENS: u64 = 200_000;
/// Empty model output is retried, never proceeded on (lesson from real runs).
pub const EMPTY_OUTPUT_RETRIES: u32 = 2;
const EMPTY_RETRY_PAUSE: Duration = Duration::from_millis(150);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LoopConfig {
    pub max_steps: u32,
    pub max_tokens: u64,
}

impl Default for LoopConfig {
    fn default() -> Self {
        Self {
            max_steps: MAX_STEPS,
            max_tokens: MAX_TOKENS,
        }
    }
}

#[derive(Debug, Error)]
pub enum LoopError {
    #[error("inference failed: {0}")]
    Inference(#[from] llm_gateway::LlmError),
    #[error("model produced empty output after {attempts} attempts")]
    EmptyOutput { attempts: u32 },
}

/// How the loop ended.
#[derive(Debug, Clone, PartialEq)]
pub enum LoopStatus {
    /// `finish(summary)` called, or the model answered without tool calls.
    Completed { summary: String },
    /// `max_steps` chat-completions dispatched without termination.
    StepLimit,
    /// Cumulative `usage.total_tokens` exceeded `max_tokens`.
    TokenLimit,
}

#[derive(Debug, Clone, PartialEq)]
pub struct LoopOutcome {
    pub status: LoopStatus,
    pub steps: u32,
    pub tokens_used: u64,
    pub cost_usd: Option<f64>,
    /// Full per-step transcript (request + response + gated tool results).
    pub transcript: Vec<LoopStep>,
}

/// The manual agent loop: chat completions with tool schemas, bounded
/// dispatch, empty-output retry. All tool outputs pass the untrusted-DATA
/// gate before re-entering the conversation.
pub struct AgentLoop<C: Inference, H: ToolHandler> {
    client: C,
    tools: H,
    model: String,
    config: LoopConfig,
}

impl<C: Inference, H: ToolHandler> AgentLoop<C, H> {
    pub fn new(client: C, tools: H, model: impl Into<String>) -> Self {
        Self {
            client,
            tools,
            model: model.into(),
            config: LoopConfig::default(),
        }
    }

    pub fn with_config(mut self, config: LoopConfig) -> Self {
        self.config = config;
        self
    }

    pub async fn run(&self, system: &str, user: &str) -> Result<LoopOutcome, LoopError> {
        let mut messages = vec![ChatMessage::system(system), ChatMessage::user(user)];
        let definitions = self.tools.definitions();
        let mut tokens_used = 0u64;
        let mut cost_usd: Option<f64> = None;
        let mut transcript: Vec<LoopStep> = Vec::new();
        let mut steps = 0u32;

        loop {
            if steps >= self.config.max_steps {
                return Ok(self.outcome(
                    LoopStatus::StepLimit,
                    steps,
                    tokens_used,
                    cost_usd,
                    transcript,
                ));
            }
            steps += 1;

            let request = ChatRequest {
                model: self.model.clone(),
                messages: messages.clone(),
                temperature: None,
                max_tokens: None,
                reasoning_effort: None,
                tools: Some(definitions.clone()),
                tool_choice: Some(ToolChoice::Mode(ToolChoiceMode::Auto)),
            };

            // Dispatch with the empty-output retry: an assistant turn with
            // neither text nor tool calls is retried, never proceeded on.
            let mut retries = 0u32;
            let response = loop {
                let response = self.client.chat(&request).await?;
                tokens_used += response
                    .usage
                    .as_ref()
                    .and_then(|usage| usage.total_tokens)
                    .unwrap_or(0);
                if let Some(turn_cost) = response.cost_usd() {
                    cost_usd = Some(cost_usd.unwrap_or(0.0) + turn_cost);
                }
                if response.has_output() {
                    break response;
                }
                if retries >= EMPTY_OUTPUT_RETRIES {
                    return Err(LoopError::EmptyOutput {
                        attempts: retries + 1,
                    });
                }
                retries += 1;
                warn!("empty model output, retrying ({retries}/{EMPTY_OUTPUT_RETRIES})");
                sleep(EMPTY_RETRY_PAUSE).await;
            };

            if tokens_used > self.config.max_tokens {
                transcript.push(self.step(steps, &request, response, Vec::new(), retries));
                return Ok(self.outcome(
                    LoopStatus::TokenLimit,
                    steps,
                    tokens_used,
                    cost_usd,
                    transcript,
                ));
            }

            let tool_calls = response.tool_calls();
            if tool_calls.is_empty() {
                transcript.push(self.step(steps, &request, response.clone(), Vec::new(), retries));
                let summary = response.text().unwrap_or_default();
                return Ok(self.outcome(
                    LoopStatus::Completed { summary },
                    steps,
                    tokens_used,
                    cost_usd,
                    transcript,
                ));
            }

            // Echo the assistant tool-call turn into the conversation first.
            messages.push(response.choices[0].message.clone());

            let mut tool_results = Vec::new();
            let mut finished: Option<String> = None;
            for call in &tool_calls {
                let record = self.execute_tool(call).await;
                if call.function.name == FINISH_TOOL && !record.is_error {
                    finished = record
                        .arguments
                        .get("summary")
                        .and_then(Value::as_str)
                        .map(str::to_owned);
                }
                // record.output is already gated untrusted DATA.
                messages.push(ChatMessage::tool(record.output.clone(), &call.id));
                tool_results.push(record);
            }

            transcript.push(self.step(steps, &request, response.clone(), tool_results, retries));

            if let Some(summary) = finished {
                return Ok(self.outcome(
                    LoopStatus::Completed { summary },
                    steps,
                    tokens_used,
                    cost_usd,
                    transcript,
                ));
            }
        }
    }

    /// Execute one requested tool call and gate its output. `finish` is
    /// validated here (non-empty `summary` string) and ends the run.
    async fn execute_tool(&self, call: &ToolCall) -> ToolResultRecord {
        let arguments: Value =
            serde_json::from_str(&call.function.arguments).unwrap_or(Value::Null);
        if call.function.name == FINISH_TOOL {
            let summary = arguments.get("summary").and_then(Value::as_str);
            return match summary {
                Some(summary) if !summary.trim().is_empty() => {
                    let gated = gate_tool_output(&ToolOutput::plain(summary), FINISH_TOOL);
                    ToolResultRecord {
                        call_id: call.id.clone(),
                        name: FINISH_TOOL.to_owned(),
                        arguments,
                        output: gated.message_content,
                        is_error: false,
                        truncated: false,
                        injection_markers: gated.injection_markers,
                    }
                }
                _ => ToolResultRecord {
                    call_id: call.id.clone(),
                    name: FINISH_TOOL.to_owned(),
                    arguments,
                    output: "error: finish requires a non-empty \"summary\" string argument"
                        .to_owned(),
                    is_error: true,
                    truncated: false,
                    injection_markers: Vec::new(),
                },
            };
        }
        if arguments.is_null() {
            return ToolResultRecord {
                call_id: call.id.clone(),
                name: call.function.name.clone(),
                arguments: Value::Null,
                output: format!(
                    "error: arguments for {} are not valid JSON: {:?}",
                    call.function.name, call.function.arguments
                ),
                is_error: true,
                truncated: false,
                injection_markers: Vec::new(),
            };
        }
        let result = self.tools.call(&call.function.name, &arguments).await;
        let (output, is_error) = match result {
            Ok(output) => (output, false),
            Err(message) => (ToolOutput::plain(message), true),
        };
        let gated = gate_tool_output(&output, &call.function.name);
        ToolResultRecord {
            call_id: call.id.clone(),
            name: call.function.name.clone(),
            arguments,
            output: gated.message_content,
            is_error,
            truncated: output.truncated,
            injection_markers: gated.injection_markers,
        }
    }

    fn step(
        &self,
        index: u32,
        request: &ChatRequest,
        response: ChatResponse,
        tool_results: Vec<ToolResultRecord>,
        empty_output_retries: u32,
    ) -> LoopStep {
        LoopStep {
            index,
            request: request.clone(),
            response,
            tool_results,
            empty_output_retries,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn outcome(
        &self,
        status: LoopStatus,
        steps: u32,
        tokens_used: u64,
        cost_usd: Option<f64>,
        transcript: Vec<LoopStep>,
    ) -> LoopOutcome {
        LoopOutcome {
            status,
            steps,
            tokens_used,
            cost_usd,
            transcript,
        }
    }
}
