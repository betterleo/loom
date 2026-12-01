//! Deterministic backend used by tests and the acceptance harness. It is not
//! shipped in release builds: the `testing` feature or `cfg(test)` gates it.

use std::collections::VecDeque;
use std::sync::Mutex;

use async_trait::async_trait;
use futures_util::stream::BoxStream;
use loom_backend::{BackendKind, CapabilityProfile, ChatBackend, LoadedModel, ModelInfo};
use loom_core::message::{
    ChatRequest, ChatResponse, FinishReason, Message, Role, StreamEvent, ToolCall, Usage,
};
use loom_core::{LoomError, LoomResult};
use serde_json::Value;
use tokio_util::sync::CancellationToken;

pub struct MockBackend {
    pub replies: Mutex<VecDeque<LoomResult<ChatResponse>>>,
    pub seen: Mutex<Vec<ChatRequest>>,
    pub concurrency: usize,
}

impl Default for MockBackend {
    fn default() -> Self {
        Self::new(vec![])
    }
}

impl MockBackend {
    pub fn new(replies: Vec<LoomResult<ChatResponse>>) -> Self {
        Self {
            replies: Mutex::new(replies.into()),
            seen: Mutex::new(vec![]),
            concurrency: 3,
        }
    }

    pub fn with_concurrency(mut self, n: usize) -> Self {
        self.concurrency = n.max(1);
        self
    }

    pub fn calls(&self) -> Vec<ChatRequest> {
        self.seen.lock().unwrap().clone()
    }
}

/// Assistant reply with optional tool calls.
pub fn reply(content: &str, calls: Vec<ToolCall>) -> ChatResponse {
    let finish_reason = if calls.is_empty() {
        FinishReason::Stop
    } else {
        FinishReason::ToolCalls
    };
    ChatResponse {
        model: "mock".into(),
        message: Message {
            role: Role::Assistant,
            content: content.into(),
            tool_calls: calls,
            tool_call_id: None,
            name: None,
            thinking: None,
        },
        usage: Usage {
            prompt_tokens: 10,
            completion_tokens: 5,
            total_tokens: 15,
            seconds: 0.1,
            ..Default::default()
        },
        finish_reason,
        raw_usage: Value::Null,
    }
}

/// Assistant reply carrying a thinking trace, for isolation tests.
pub fn reply_with_thinking(content: &str, thinking: &str) -> ChatResponse {
    let mut r = reply(content, vec![]);
    r.message.thinking = Some(thinking.into());
    r
}

#[async_trait]
impl ChatBackend for MockBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Ollama
    }

    fn base_url(&self) -> &str {
        "mock://"
    }

    fn concurrency(&self) -> usize {
        self.concurrency
    }

    async fn chat(&self, req: &ChatRequest) -> LoomResult<ChatResponse> {
        self.seen.lock().unwrap().push(req.clone());
        self.replies
            .lock()
            .unwrap()
            .pop_front()
            .unwrap_or_else(|| {
                Err(LoomError::Backend {
                    backend: "mock".into(),
                    message: "没有更多预设回复".into(),
                })
            })
    }

    async fn chat_stream(
        &self,
        _req: ChatRequest,
        _cancel: CancellationToken,
    ) -> LoomResult<BoxStream<'static, LoomResult<StreamEvent>>> {
        Err(LoomError::Internal("mock 不支持流式".into()))
    }

    async fn list_models(&self) -> LoomResult<Vec<ModelInfo>> {
        Ok(vec![ModelInfo { name: "mock".into(), ..Default::default() }])
    }

    async fn loaded_models(&self) -> LoomResult<Vec<LoadedModel>> {
        Ok(vec![])
    }

    async fn probe(&self, _model: &str) -> LoomResult<CapabilityProfile> {
        Err(LoomError::Internal("mock 不提供能力画像".into()))
    }

    async fn embed(&self, _model: &str, _input: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        Ok(vec![])
    }
}
