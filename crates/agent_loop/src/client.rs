use std::future::Future;

use llm_gateway::{ChatRequest, ChatResponse, LlmError, MachineLlmClient};

/// The inference dependency of the agent loop. Implemented for
/// `MachineLlmClient`; tests inject stubs (or a client pointed at a local
/// stub server) so tool-call sequences are scripted.
pub trait Inference: Send + Sync {
    fn chat(
        &self,
        request: &ChatRequest,
    ) -> impl Future<Output = Result<ChatResponse, LlmError>> + Send;
}

impl Inference for MachineLlmClient {
    fn chat(
        &self,
        request: &ChatRequest,
    ) -> impl Future<Output = Result<ChatResponse, LlmError>> + Send {
        MachineLlmClient::chat(self, request)
    }
}
