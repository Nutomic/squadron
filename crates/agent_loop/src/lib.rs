//! `agent_loop`: the Squadron Lab manual tool-calling agent loop.
//!
//! Chat-completions dispatch with tool schemas (`llm_gateway`), bounded
//! iterations/tokens, empty-output retry, and injectable tools
//! (`ToolHandler`). Every tool output is untrusted DATA: it passes the
//! JSON-envelope gate and the injection scan from `prompts` before it is fed
//! back to the model. The full per-step transcript is exposed on the outcome;
//! persistence wiring is a later step.
//!
//! PoC reference tools (`BuiltinTools`: read_file, write_file, edit_file,
//! list_dir, run_cmd, finish) live in `builtin`; production tool sets arrive
//! with steps 3/4.

pub mod builtin;
pub mod client;
pub mod runner;
pub mod tools;
pub mod transcript;

pub use builtin::{BuiltinTools, RUN_CMD_OUTPUT_CAP, RUN_CMD_TIMEOUT};
pub use client::Inference;
pub use runner::{
    AgentLoop, LoopConfig, LoopError, LoopOutcome, LoopStatus, EMPTY_OUTPUT_RETRIES, MAX_STEPS,
    MAX_TOKENS,
};
pub use tools::{gate_tool_output, GatedToolResult, ToolHandler, ToolOutput, FINISH_TOOL};
pub use transcript::{LoopStep, ToolResultRecord};
