//! Ollama adapter (FR-02): native `/api/chat`, `/api/tags`, `/api/ps`,
//! `/api/show`, `/api/embed`.
//!
//! `options.num_ctx` is written on *every* request. Ollama falls back to a
//! small default otherwise, which is the root cause of most "the model forgot
//! the instructions" incidents.

use std::time::{Duration, Instant};

use async_trait::async_trait;
use futures_util::{stream::BoxStream, StreamExt};
use loom_core::message::{
    ChatRequest, ChatResponse, FinishReason, Message, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use loom_core::{LoomError, LoomResult};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::capability::CapabilityProfile;
use crate::normalize;
use crate::{BackendConfig, BackendKind, ChatBackend, LoadedModel, ModelInfo};

const DEFAULT_NUM_CTX: u32 = 8192;

pub struct OllamaBackend {
    cfg: BackendConfig,
    client: reqwest::Client,
}

impl OllamaBackend {
    pub fn new(cfg: BackendConfig, client: reqwest::Client) -> Self {
        Self { cfg, client }
    }

    fn url(&self, path: &str) -> String {
        format!("{}{}", self.cfg.base_url.trim_end_matches('/'), path)
    }

    fn build_body(&self, req: &ChatRequest, stream: bool) -> Value {
        let messages: Vec<Value> = req.messages.iter().map(to_ollama_message).collect();
        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "stream": stream,
            "options": {
                // Always explicit (FR-02 acceptance criterion).
                "num_ctx": req.num_ctx.unwrap_or(DEFAULT_NUM_CTX),
            }
        });
        let opts = body["options"].as_object_mut().unwrap();
        if let Some(t) = req.temperature {
            opts.insert("temperature".into(), json!(t));
        }
        if let Some(m) = req.max_tokens {
            opts.insert("num_predict".into(), json!(m));
        }
        if !req.stop.is_empty() {
            opts.insert("stop".into(), json!(req.stop));
        }
        if let Some(k) = &req.keep_alive {
            body["keep_alive"] = json!(k);
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req.tools.iter().map(to_ollama_tool).collect::<Vec<_>>());
        }
        if req.json_mode {
            body["format"] = json!("json");
        }
        body
    }
}

fn to_ollama_message(m: &Message) -> Value {
    let mut v = json!({ "role": m.role.as_str(), "content": m.content });
    if !m.tool_calls.is_empty() {
        v["tool_calls"] = json!(m
            .tool_calls
            .iter()
            .map(|c| json!({ "id": c.id, "function": { "name": c.name, "arguments": c.arguments } }))
            .collect::<Vec<_>>());
    }
    if let Some(id) = &m.tool_call_id {
        // Ollama keys tool results by tool name, not by call id.
        if let Some(name) = &m.name {
            v["tool_name"] = json!(name);
        }
        let _ = id;
    }
    if let Some(t) = &m.thinking {
        v["thinking"] = json!(t);
    }
    v
}

fn to_ollama_tool(t: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": t.name,
            "description": t.description,
            "parameters": t.parameters,
        }
    })
}

fn usage_from(v: &Value, wall_seconds: f64) -> Usage {
    let ns = |k: &str| v.get(k).and_then(|x| x.as_u64()).unwrap_or(0) as f64 / 1e9;
    let total = ns("total_duration");
    Usage {
        prompt_tokens: v.get("prompt_eval_count").and_then(|x| x.as_u64()).unwrap_or(0),
        completion_tokens: v.get("eval_count").and_then(|x| x.as_u64()).unwrap_or(0),
        total_tokens: v.get("prompt_eval_count").and_then(|x| x.as_u64()).unwrap_or(0)
            + v.get("eval_count").and_then(|x| x.as_u64()).unwrap_or(0),
        thinking_tokens: 0,
        seconds: if total > 0.0 { total } else { wall_seconds },
        peak_mem_mb: 0.0,
        time_to_first_token_ms: None,
        queue_position: None,
    }
}

fn finish_from(v: &Value) -> FinishReason {
    match v.get("done_reason").and_then(|x| x.as_str()).unwrap_or("") {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        _ => {
            if v.get("message")
                .and_then(|m| m.get("tool_calls"))
                .and_then(|t| t.as_array())
                .map(|a| !a.is_empty())
                .unwrap_or(false)
            {
                FinishReason::ToolCalls
            } else {
                FinishReason::Unknown
            }
        }
    }
}

pub fn map_reqwest(e: reqwest::Error) -> LoomError {
    if e.is_timeout() {
        LoomError::Timeout(format!("请求超时: {e}"))
    } else if e.is_connect() {
        LoomError::Network(format!("无法连接后端: {e}"))
    } else {
        LoomError::Network(e.to_string())
    }
}

async fn ensure_ok(resp: reqwest::Response, backend: &str) -> LoomResult<reqwest::Response> {
    if resp.status().is_success() {
        return Ok(resp);
    }
    let status = resp.status();
    let body = resp.text().await.unwrap_or_default();
    let body: String = body.chars().take(600).collect();
    Err(LoomError::Backend { backend: backend.to_string(), message: format!("HTTP {status}: {body}") })
}

/// Shared with the OpenAI-compatible adapter so status handling cannot drift.
pub(crate) async fn ensure_ok_pub(
    resp: reqwest::Response,
    backend: &str,
) -> LoomResult<reqwest::Response> {
    ensure_ok(resp, backend).await
}

#[async_trait]
impl ChatBackend for OllamaBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::Ollama
    }

    fn base_url(&self) -> &str {
        &self.cfg.base_url
    }

    fn concurrency(&self) -> usize {
        self.cfg.concurrency
    }

    async fn chat(&self, req: &ChatRequest) -> LoomResult<ChatResponse> {
        let started = Instant::now();
        let body = self.build_body(req, false);
        let resp = self
            .client
            .post(self.url("/api/chat"))
            .json(&body)
            .send()
            .await
            .map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "ollama").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;

        let msg = v.get("message").cloned().unwrap_or(Value::Null);
        let tool_calls = match msg.get("tool_calls") {
            Some(tc) => normalize::normalize_ollama_tool_calls(tc)
                .map_err(|e| LoomError::Backend { backend: "ollama".into(), message: e })?,
            None => vec![],
        };

        Ok(ChatResponse {
            model: v.get("model").and_then(|m| m.as_str()).unwrap_or(&req.model).to_string(),
            message: Message {
                role: Role::Assistant,
                content: msg.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string(),
                tool_calls,
                tool_call_id: None,
                name: None,
                thinking: msg.get("thinking").and_then(|t| t.as_str()).map(String::from),
            },
            usage: usage_from(&v, started.elapsed().as_secs_f64()),
            finish_reason: finish_from(&v),
            raw_usage: v,
        })
    }

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> LoomResult<BoxStream<'static, LoomResult<StreamEvent>>> {
        let body = self.build_body(&req, true);
        let client = self.client.clone();
        let url = self.url("/api/chat");
        let started = Instant::now();
        let model = req.model.clone();

        let resp = client.post(&url).json(&body).send().await.map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "ollama").await?;

        let s = async_stream::stream! {
            let mut bytes = resp.bytes_stream();
            let mut buf = String::new();
            let mut content = String::new();
            let mut thinking = String::new();
            let mut calls: Vec<ToolCall> = Vec::new();
            let mut finished = false;

            'outer: loop {
                if cancel.is_cancelled() {
                    return;
                }
                let chunk = match bytes.next().await {
                    Some(Ok(c)) => c,
                    Some(Err(e)) => {
                        yield Err(map_reqwest(e));
                        return;
                    }
                    None => break,
                };
                buf.push_str(&String::from_utf8_lossy(&chunk));

                while let Some(pos) = buf.find('\n') {
                    let line = buf[..pos].trim().to_string();
                    buf.drain(..=pos);
                    if line.is_empty() {
                        continue;
                    }
                    let v: Value = match serde_json::from_str(&line) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };
                    if let Some(m) = v.get("message") {
                        if let Some(c) = m.get("content").and_then(|x| x.as_str()) {
                            if !c.is_empty() {
                                content.push_str(c);
                                yield Ok(StreamEvent::Delta(c.to_string()));
                            }
                        }
                        if let Some(t) = m.get("thinking").and_then(|x| x.as_str()) {
                            if !t.is_empty() {
                                thinking.push_str(t);
                                yield Ok(StreamEvent::Thinking(t.to_string()));
                            }
                        }
                        if let Some(tc) = m.get("tool_calls") {
                            if let Ok(cs) = normalize::normalize_ollama_tool_calls(tc) {
                                for c in cs {
                                    calls.push(c.clone());
                                    yield Ok(StreamEvent::ToolCall(c));
                                }
                            }
                        }
                    }
                    if v.get("done").and_then(|d| d.as_bool()).unwrap_or(false) {
                        yield Ok(StreamEvent::Done(ChatResponse {
                            model: model.clone(),
                            message: Message {
                                role: Role::Assistant,
                                content: content.clone(),
                                tool_calls: calls.clone(),
                                tool_call_id: None,
                                name: None,
                                thinking: if thinking.is_empty() { None } else { Some(thinking.clone()) },
                            },
                            usage: usage_from(&v, started.elapsed().as_secs_f64()),
                            finish_reason: finish_from(&v),
                            raw_usage: v.clone(),
                        }));
                        finished = true;
                        break 'outer;
                    }
                }
            }

            if !finished {
                yield Ok(StreamEvent::Done(ChatResponse {
                    model: model.clone(),
                    message: Message {
                        role: Role::Assistant,
                        content: content.clone(),
                        tool_calls: calls.clone(),
                        tool_call_id: None,
                        name: None,
                        thinking: if thinking.is_empty() { None } else { Some(thinking) },
                    },
                    usage: Usage { seconds: started.elapsed().as_secs_f64(), ..Default::default() },
                    finish_reason: FinishReason::Unknown,
                    raw_usage: Value::Null,
                }));
            }
        };

        Ok(Box::pin(s))
    }

    async fn list_models(&self) -> LoomResult<Vec<ModelInfo>> {
        let resp = self.client.get(self.url("/api/tags")).send().await.map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "ollama").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
            for m in arr {
                let details = m.get("details").cloned().unwrap_or(Value::Null);
                out.push(ModelInfo {
                    name: m.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                    size: m.get("size").and_then(|s| s.as_u64()),
                    digest: m.get("digest").and_then(|d| d.as_str()).map(String::from),
                    family: details.get("family").and_then(|f| f.as_str()).map(String::from),
                    parameter_size: details.get("parameter_size").and_then(|f| f.as_str()).map(String::from),
                    quantization: details.get("quantization_level").and_then(|f| f.as_str()).map(String::from),
                    context_limit: None,
                    capabilities: vec![],
                });
            }
        }
        Ok(out)
    }

    async fn loaded_models(&self) -> LoomResult<Vec<LoadedModel>> {
        let resp = self.client.get(self.url("/api/ps")).send().await.map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "ollama").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("models").and_then(|m| m.as_array()) {
            for m in arr {
                out.push(LoadedModel {
                    name: m.get("name").and_then(|n| n.as_str()).unwrap_or("").to_string(),
                    size_vram: m.get("size_vram").and_then(|s| s.as_u64()),
                });
            }
        }
        Ok(out)
    }

    async fn probe(&self, model: &str) -> LoomResult<CapabilityProfile> {
        let resp = self
            .client
            .post(self.url("/api/show"))
            .json(&json!({ "model": model }))
            .send()
            .await
            .map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "ollama").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;

        let caps: Vec<String> = v
            .get("capabilities")
            .and_then(|c| c.as_array())
            .map(|a| a.iter().filter_map(|x| x.as_str().map(String::from)).collect())
            .unwrap_or_default();

        let mut profile = CapabilityProfile::new("ollama", model);
        profile.native_tools = caps.iter().any(|c| c == "tools");
        profile.thinking = caps.iter().any(|c| c == "thinking");
        profile.embedding = caps.iter().any(|c| c == "embedding");
        profile.parallelism = self.cfg.concurrency as u32;
        profile.streaming = true;
        profile.digest = v
            .get("details")
            .and_then(|d| d.get("parent_model"))
            .and_then(|p| p.as_str())
            .unwrap_or("")
            .to_string();

        // Context length lives under model_info with architecture-specific keys.
        if let Some(info) = v.get("model_info").and_then(|i| i.as_object()) {
            for (k, val) in info {
                if k.ends_with(".context_length") || k == "context_length" {
                    if let Some(n) = val.as_u64() {
                        profile.context_limit = n as u32;
                        break;
                    }
                }
            }
        }
        if profile.context_limit == 0 {
            profile.context_limit = DEFAULT_NUM_CTX;
        }
        if !profile.native_tools {
            profile.degraded = true;
            profile.notes.push("模型不支持原生工具调用，将使用受约束 JSON 文本协议".into());
        }
        Ok(profile)
    }

    async fn embed(&self, model: &str, input: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        let resp = self
            .client
            .post(self.url("/api/embed"))
            .json(&json!({ "model": model, "input": input }))
            .send()
            .await
            .map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "ollama").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        let arr = v
            .get("embeddings")
            .and_then(|e| e.as_array())
            .ok_or_else(|| LoomError::Backend { backend: "ollama".into(), message: "响应缺少 embeddings".into() })?;
        let mut out = Vec::new();
        for e in arr {
            let vec: Vec<f32> = e
                .as_array()
                .map(|a| a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
                .unwrap_or_default();
            out.push(vec);
        }
        Ok(out)
    }
}

/// Shared helper: bounded wait used by health probes.
pub async fn with_timeout<T>(dur: Duration, fut: impl std::future::Future<Output = LoomResult<T>>) -> LoomResult<T> {
    match tokio::time::timeout(dur, fut).await {
        Ok(r) => r,
        Err(_) => Err(LoomError::Timeout(format!("超过 {} 秒", dur.as_secs()))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> OllamaBackend {
        OllamaBackend::new(BackendConfig::ollama(), reqwest::Client::new())
    }

    #[test]
    fn num_ctx_is_always_present() {
        let b = backend();
        let req = ChatRequest { model: "m".into(), ..Default::default() };
        let body = b.build_body(&req, false);
        assert!(body["options"]["num_ctx"].is_number(), "num_ctx must never be omitted");
    }

    #[test]
    fn explicit_num_ctx_is_respected() {
        let b = backend();
        let req = ChatRequest { model: "m".into(), num_ctx: Some(32768), ..Default::default() };
        let body = b.build_body(&req, false);
        assert_eq!(body["options"]["num_ctx"], 32768);
    }

    #[test]
    fn tool_message_carries_tool_name() {
        let m = Message::tool_result("c1", "read_file", "body");
        let v = to_ollama_message(&m);
        assert_eq!(v["role"], "tool");
        assert_eq!(v["tool_name"], "read_file");
    }
}
