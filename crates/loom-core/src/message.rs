//! The single inference abstraction (FR-01).
//!
//! Upper layers only ever see `ChatRequest` / `ChatResponse`. Backend
//! differences — SSE framing, tool-call argument encoding, context-window
//! knobs — are resolved inside the adapters in `loom-backend`.

use serde::{Deserialize, Serialize};
use serde_json::Value;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Role {
    System,
    User,
    Assistant,
    Tool,
}

impl Role {
    pub fn as_str(&self) -> &'static str {
        match self {
            Role::System => "system",
            Role::User => "user",
            Role::Assistant => "assistant",
            Role::Tool => "tool",
        }
    }
}

/// Normalized tool call (FR-06). `arguments` is always a JSON object here,
/// regardless of whether the backend sent an object (Ollama) or a string
/// (OpenAI-compatible).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolCall {
    pub id: String,
    pub name: String,
    pub arguments: Value,
}

impl ToolCall {
    pub fn new(name: impl Into<String>, arguments: Value) -> Self {
        Self {
            id: format!("call_{}", uuid::Uuid::new_v4().simple()),
            name: name.into(),
            arguments,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Message {
    pub role: Role,
    #[serde(default)]
    pub content: String,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub tool_calls: Vec<ToolCall>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_call_id: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub name: Option<String>,
    /// Reasoning traces are kept separate so they never leak into a child's
    /// parent context (FR-33) and can be dropped before summarization.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub thinking: Option<String>,
}

impl Message {
    pub fn system(s: impl Into<String>) -> Self {
        Self { role: Role::System, content: s.into(), tool_calls: vec![], tool_call_id: None, name: None, thinking: None }
    }
    pub fn user(s: impl Into<String>) -> Self {
        Self { role: Role::User, content: s.into(), tool_calls: vec![], tool_call_id: None, name: None, thinking: None }
    }
    pub fn assistant(s: impl Into<String>) -> Self {
        Self { role: Role::Assistant, content: s.into(), tool_calls: vec![], tool_call_id: None, name: None, thinking: None }
    }
    pub fn tool_result(call_id: impl Into<String>, name: impl Into<String>, s: impl Into<String>) -> Self {
        Self {
            role: Role::Tool,
            content: s.into(),
            tool_calls: vec![],
            tool_call_id: Some(call_id.into()),
            name: Some(name.into()),
            thinking: None,
        }
    }
    pub fn with_thinking(mut self, t: Option<String>) -> Self {
        self.thinking = t;
        self
    }
}

/// Declarative tool description handed to the model (FR-26).
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ToolSpec {
    pub name: String,
    pub description: String,
    pub parameters: Value,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct ChatRequest {
    pub model: String,
    pub messages: Vec<Message>,
    #[serde(default)]
    pub tools: Vec<ToolSpec>,
    #[serde(default)]
    pub temperature: Option<f32>,
    #[serde(default)]
    pub max_tokens: Option<u32>,
    #[serde(default)]
    pub stop: Vec<String>,
    #[serde(default)]
    pub stream: bool,
    /// Ollama's context length is not the model maximum; it must be written
    /// explicitly on every request (FR-02 acceptance criterion).
    #[serde(default)]
    pub num_ctx: Option<u32>,
    #[serde(default)]
    pub keep_alive: Option<String>,
    #[serde(default)]
    pub json_mode: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize, Default)]
#[serde(rename_all = "snake_case")]
pub enum FinishReason {
    Stop,
    Length,
    ToolCalls,
    ContentFilter,
    #[default]
    Unknown,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize, Default)]
pub struct Usage {
    pub prompt_tokens: u64,
    pub completion_tokens: u64,
    pub total_tokens: u64,
    pub thinking_tokens: u64,
    /// Wall-clock seconds for the whole call, including queueing.
    pub seconds: f64,
    pub peak_mem_mb: f64,
    pub time_to_first_token_ms: Option<f64>,
    pub queue_position: Option<u32>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct ChatResponse {
    pub model: String,
    pub message: Message,
    pub usage: Usage,
    pub finish_reason: FinishReason,
    /// Backend-reported extras kept for the trace, never interpreted upstream.
    #[serde(default, skip_serializing_if = "Value::is_null")]
    pub raw_usage: Value,
}

/// Streaming is expressed as a small closed set so the CLI can render it and
/// the orchestrator can cancel it uniformly (FR-36).
#[derive(Debug, Clone, PartialEq)]
pub enum StreamEvent {
    Delta(String),
    Thinking(String),
    ToolCall(ToolCall),
    Done(ChatResponse),
}

/// Task class drives model routing (FR-07).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskClass {
    Plan,
    Code,
    Summarize,
    Embed,
}

impl TaskClass {
    pub fn as_str(&self) -> &'static str {
        match self {
            TaskClass::Plan => "plan",
            TaskClass::Code => "code",
            TaskClass::Summarize => "summarize",
            TaskClass::Embed => "embed",
        }
    }
}
