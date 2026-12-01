//! OpenAI-compatible adapter (FR-03): oMLX and any allowlisted remote service.
//!
//! Two things are specific to this adapter:
//!   1. SSE framing — parsed incrementally, never buffered whole.
//!   2. Single-instance concurrency — requests queue and the queue position is
//!      surfaced, because "why is it slow" must be answerable.

use std::collections::BTreeMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Instant;

use async_trait::async_trait;
use futures_util::{stream::BoxStream, StreamExt};
use loom_core::message::{
    ChatRequest, ChatResponse, FinishReason, Message, Role, StreamEvent, ToolCall, ToolSpec, Usage,
};
use loom_core::{LoomError, LoomResult};
use serde_json::{json, Value};
use tokio::sync::Semaphore;
use tokio_util::sync::CancellationToken;

use crate::capability::CapabilityProfile;
use crate::normalize;
use crate::ollama::{ensure_ok_pub as ensure_ok, map_reqwest};
use crate::{BackendConfig, BackendKind, ChatBackend, LoadedModel, ModelInfo};

pub struct OpenAiBackend {
    cfg: BackendConfig,
    client: reqwest::Client,
    sem: Arc<Semaphore>,
    waiting: Arc<AtomicUsize>,
}

impl OpenAiBackend {
    pub fn new(cfg: BackendConfig, client: reqwest::Client) -> Self {
        let permits = cfg.concurrency.max(1);
        Self {
            cfg,
            client,
            sem: Arc::new(Semaphore::new(permits)),
            waiting: Arc::new(AtomicUsize::new(0)),
        }
    }

    fn root(&self) -> String {
        let b = self.cfg.base_url.trim_end_matches('/');
        if b.ends_with("/v1") {
            b.to_string()
        } else {
            format!("{b}/v1")
        }
    }

    fn endpoint(&self, path: &str) -> String {
        format!("{}/{}", self.root(), path.trim_start_matches('/'))
    }

    fn auth(&self, rb: reqwest::RequestBuilder) -> reqwest::RequestBuilder {
        match &self.cfg.api_key {
            Some(k) if !k.is_empty() => rb.bearer_auth(k),
            _ => rb,
        }
    }

    /// Position in the queue at the moment the request arrived (1 == no wait).
    fn enter_queue(&self) -> usize {
        self.waiting.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn leave_queue(&self) {
        self.waiting.fetch_sub(1, Ordering::SeqCst);
    }

    async fn acquire(&self) -> LoomResult<tokio::sync::SemaphorePermit<'_>> {
        self.sem
            .acquire()
            .await
            .map_err(|_| LoomError::Internal("并发闸门已关闭".into()))
    }

    fn build_body(&self, req: &ChatRequest, stream: bool) -> Value {
        let messages: Vec<Value> = req.messages.iter().map(to_openai_message).collect();
        let mut body = json!({
            "model": req.model,
            "messages": messages,
            "stream": stream,
        });
        if let Some(t) = req.temperature {
            body["temperature"] = json!(t);
        }
        if let Some(m) = req.max_tokens {
            body["max_tokens"] = json!(m);
        }
        if !req.stop.is_empty() {
            body["stop"] = json!(req.stop);
        }
        if !req.tools.is_empty() {
            body["tools"] = json!(req.tools.iter().map(to_openai_tool).collect::<Vec<_>>());
            body["tool_choice"] = json!("auto");
        }
        if req.json_mode {
            body["response_format"] = json!({ "type": "json_object" });
        }
        if stream {
            body["stream_options"] = json!({ "include_usage": true });
        }
        body
    }
}

fn to_openai_message(m: &Message) -> Value {
    match m.role {
        Role::Tool => json!({
            "role": "tool",
            "tool_call_id": m.tool_call_id.clone().unwrap_or_default(),
            "content": m.content,
        }),
        Role::Assistant if !m.tool_calls.is_empty() => json!({
            "role": "assistant",
            "content": if m.content.is_empty() { Value::Null } else { json!(m.content) },
            "tool_calls": m.tool_calls.iter().map(|c| json!({
                "id": c.id,
                "type": "function",
                "function": {
                    "name": c.name,
                    // OpenAI wire format requires a string.
                    "arguments": c.arguments.to_string(),
                }
            })).collect::<Vec<_>>(),
        }),
        _ => json!({ "role": m.role.as_str(), "content": m.content }),
    }
}

fn to_openai_tool(t: &ToolSpec) -> Value {
    json!({
        "type": "function",
        "function": {
            "name": t.name,
            "description": t.description,
            "parameters": t.parameters,
        }
    })
}

fn parse_finish(s: &str) -> FinishReason {
    match s {
        "stop" => FinishReason::Stop,
        "length" => FinishReason::Length,
        "tool_calls" => FinishReason::ToolCalls,
        "content_filter" => FinishReason::ContentFilter,
        _ => FinishReason::Unknown,
    }
}

#[async_trait]
impl ChatBackend for OpenAiBackend {
    fn kind(&self) -> BackendKind {
        BackendKind::OpenAiCompat
    }

    fn base_url(&self) -> &str {
        &self.cfg.base_url
    }

    fn concurrency(&self) -> usize {
        self.cfg.concurrency.max(1)
    }

    async fn chat(&self, req: &ChatRequest) -> LoomResult<ChatResponse> {
        let pos = self.enter_queue();
        let started = Instant::now();
        let permit = self.acquire().await;
        self.leave_queue();
        let _permit = permit?;

        let body = self.build_body(req, false);
        let resp = self
            .auth(self.client.post(self.endpoint("chat/completions")))
            .json(&body)
            .send()
            .await
            .map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "openai-compat").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;

        let choice = v
            .get("choices")
            .and_then(|c| c.as_array())
            .and_then(|a| a.first())
            .ok_or_else(|| LoomError::Backend {
                backend: "openai-compat".into(),
                message: format!("响应缺少 choices: {}", truncate(&v.to_string(), 300)),
            })?;

        let msg = choice.get("message").cloned().unwrap_or(Value::Null);
        let tool_calls = match msg.get("tool_calls") {
            Some(tc) if tc.as_array().map(|a| !a.is_empty()).unwrap_or(false) => {
                normalize::normalize_openai_tool_calls(tc).map_err(|e| LoomError::Backend {
                    backend: "openai-compat".into(),
                    message: e,
                })?
            }
            _ => vec![],
        };

        let usage_v = v.get("usage").cloned().unwrap_or(Value::Null);
        let mut usage = Usage {
            prompt_tokens: usage_v.get("prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            completion_tokens: usage_v.get("completion_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            total_tokens: usage_v.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(0),
            thinking_tokens: usage_v
                .get("completion_tokens_details")
                .and_then(|d| d.get("reasoning_tokens"))
                .and_then(|x| x.as_u64())
                .unwrap_or(0),
            seconds: started.elapsed().as_secs_f64(),
            peak_mem_mb: 0.0,
            time_to_first_token_ms: None,
            queue_position: Some(pos as u32),
        };
        if usage.total_tokens == 0 {
            usage.total_tokens = usage.prompt_tokens + usage.completion_tokens;
        }

        Ok(ChatResponse {
            model: v.get("model").and_then(|m| m.as_str()).unwrap_or(&req.model).to_string(),
            message: Message {
                role: Role::Assistant,
                content: msg.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string(),
                tool_calls,
                tool_call_id: None,
                name: None,
                thinking: msg
                    .get("reasoning_content")
                    .or_else(|| msg.get("reasoning"))
                    .and_then(|t| t.as_str())
                    .map(String::from),
            },
            finish_reason: choice
                .get("finish_reason")
                .and_then(|f| f.as_str())
                .map(parse_finish)
                .unwrap_or(FinishReason::Unknown),
            usage,
            raw_usage: v,
        })
    }

    async fn chat_stream(
        &self,
        req: ChatRequest,
        cancel: CancellationToken,
    ) -> LoomResult<BoxStream<'static, LoomResult<StreamEvent>>> {
        let pos = self.enter_queue();
        let started = Instant::now();
        let body = self.build_body(&req, true);
        let rb = self.auth(self.client.post(self.endpoint("chat/completions"))).json(&body);

        // Acquire before sending so a queued request does not occupy a socket.
        let permit = self.sem.clone().acquire_owned().await;
        self.leave_queue();
        let permit = permit.map_err(|_| LoomError::Internal("并发闸门已关闭".into()))?;

        let resp = rb.send().await.map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "openai-compat").await?;
        let is_sse = resp
            .headers()
            .get(reqwest::header::CONTENT_TYPE)
            .and_then(|v| v.to_str().ok())
            .map(|v| v.contains("event-stream"))
            .unwrap_or(true);
        let model = req.model.clone();

        let s = async_stream::stream! {
            let _permit = permit;
            if !is_sse {
                // Some servers ignore stream=true and answer with one JSON body.
                let v: Value = match resp.json().await {
                    Ok(v) => v,
                    Err(e) => { yield Err(map_reqwest(e)); return; }
                };
                let choice = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()).cloned().unwrap_or(Value::Null);
                let msg = choice.get("message").cloned().unwrap_or(Value::Null);
                let text = msg.get("content").and_then(|c| c.as_str()).unwrap_or("").to_string();
                if !text.is_empty() { yield Ok(StreamEvent::Delta(text.clone())); }
                let calls = msg.get("tool_calls").and_then(|tc| normalize::normalize_openai_tool_calls(tc).ok()).unwrap_or_default();
                yield Ok(StreamEvent::Done(ChatResponse {
                    model: model.clone(),
                    message: Message {
                        role: Role::Assistant,
                        content: text,
                        tool_calls: calls,
                        tool_call_id: None,
                        name: None,
                        thinking: msg.get("reasoning_content").and_then(|t| t.as_str()).map(String::from),
                    },
                    usage: Usage { seconds: started.elapsed().as_secs_f64(), queue_position: Some(pos as u32), ..Default::default() },
                    finish_reason: FinishReason::Unknown,
                    raw_usage: v,
                }));
                return;
            }

            let mut bytes = resp.bytes_stream();
            let mut buf = String::new();
            let mut content = String::new();
            let mut thinking = String::new();
            let mut partials: BTreeMap<usize, (String, String, String)> = BTreeMap::new();
            let mut finish = FinishReason::Unknown;
            let mut usage = Usage { queue_position: Some(pos as u32), ..Default::default() };
            let mut first_token_ms: Option<f64> = None;

            loop {
                if cancel.is_cancelled() {
                    return;
                }
                let chunk = match bytes.next().await {
                    Some(Ok(c)) => c,
                    Some(Err(e)) => { yield Err(map_reqwest(e)); return; }
                    None => break,
                };
                buf.push_str(&String::from_utf8_lossy(&chunk));

                while let Some(nl) = buf.find('\n') {
                    let line = buf[..nl].trim_end_matches('\r').to_string();
                    buf.drain(..=nl);
                    let Some(data) = line.strip_prefix("data:") else { continue };
                    let data = data.trim();
                    if data.is_empty() { continue; }
                    if data == "[DONE]" { break; }

                    let v: Value = match serde_json::from_str(data) {
                        Ok(v) => v,
                        Err(_) => continue,
                    };

                    if let Some(u) = v.get("usage") {
                        if u.is_object() {
                            usage.prompt_tokens = u.get("prompt_tokens").and_then(|x| x.as_u64()).unwrap_or(usage.prompt_tokens);
                            usage.completion_tokens = u.get("completion_tokens").and_then(|x| x.as_u64()).unwrap_or(usage.completion_tokens);
                            usage.total_tokens = u.get("total_tokens").and_then(|x| x.as_u64()).unwrap_or(usage.total_tokens);
                        }
                    }

                    let Some(choice) = v.get("choices").and_then(|c| c.as_array()).and_then(|a| a.first()) else { continue };
                    if let Some(fr) = choice.get("finish_reason").and_then(|f| f.as_str()) {
                        finish = parse_finish(fr);
                    }
                    let Some(delta) = choice.get("delta") else { continue };

                    if let Some(c) = delta.get("content").and_then(|x| x.as_str()) {
                        if !c.is_empty() {
                            if first_token_ms.is_none() {
                                first_token_ms = Some(started.elapsed().as_secs_f64() * 1000.0);
                            }
                            content.push_str(c);
                            yield Ok(StreamEvent::Delta(c.to_string()));
                        }
                    }
                    if let Some(t) = delta.get("reasoning_content").and_then(|x| x.as_str()) {
                        if !t.is_empty() {
                            thinking.push_str(t);
                            yield Ok(StreamEvent::Thinking(t.to_string()));
                        }
                    }
                    if let Some(tcs) = delta.get("tool_calls").and_then(|t| t.as_array()) {
                        for tc in tcs {
                            let idx = tc.get("index").and_then(|i| i.as_u64()).unwrap_or(0) as usize;
                            let e = partials.entry(idx).or_insert_with(|| (String::new(), String::new(), String::new()));
                            if let Some(id) = tc.get("id").and_then(|i| i.as_str()) {
                                if !id.is_empty() { e.0 = id.to_string(); }
                            }
                            if let Some(f) = tc.get("function") {
                                if let Some(n) = f.get("name").and_then(|x| x.as_str()) {
                                    if !n.is_empty() { e.1 = n.to_string(); }
                                }
                                if let Some(a) = f.get("arguments").and_then(|x| x.as_str()) {
                                    e.2.push_str(a);
                                }
                            }
                        }
                    }
                }
            }

            let mut calls = Vec::new();
            for (_, (id, name, args)) in partials {
                if name.is_empty() { continue; }
                let arguments = if args.trim().is_empty() {
                    Value::Object(Default::default())
                } else {
                    match serde_json::from_str::<Value>(&args) {
                        Ok(v) => v,
                        Err(_) => {
                            yield Err(LoomError::Backend {
                                backend: "openai-compat".into(),
                                message: format!("流式工具参数不是合法 JSON: {}", truncate(&args, 200)),
                            });
                            return;
                        }
                    }
                };
                calls.push(ToolCall { id, name, arguments });
            }
            for c in &calls {
                yield Ok(StreamEvent::ToolCall(c.clone()));
            }

            if usage.total_tokens == 0 {
                usage.total_tokens = usage.prompt_tokens + usage.completion_tokens;
            }
            usage.seconds = started.elapsed().as_secs_f64();
            usage.time_to_first_token_ms = first_token_ms;

            yield Ok(StreamEvent::Done(ChatResponse {
                model: model.clone(),
                message: Message {
                    role: Role::Assistant,
                    content,
                    tool_calls: calls,
                    tool_call_id: None,
                    name: None,
                    thinking: if thinking.is_empty() { None } else { Some(thinking) },
                },
                usage,
                finish_reason: finish,
                raw_usage: Value::Null,
            }));
        };

        Ok(Box::pin(s))
    }

    async fn list_models(&self) -> LoomResult<Vec<ModelInfo>> {
        let resp = self
            .auth(self.client.get(self.endpoint("models")))
            .send()
            .await
            .map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "openai-compat").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        let mut out = Vec::new();
        if let Some(arr) = v.get("data").and_then(|d| d.as_array()) {
            for m in arr {
                out.push(ModelInfo {
                    name: m.get("id").and_then(|i| i.as_str()).unwrap_or("").to_string(),
                    size: None,
                    digest: m.get("created").map(|c| c.to_string()),
                    family: m.get("model_type").and_then(|t| t.as_str()).map(String::from),
                    parameter_size: None,
                    quantization: None,
                    context_limit: m.get("max_model_len").and_then(|c| c.as_u64()).map(|c| c as u32),
                    capabilities: vec![],
                });
            }
        }
        Ok(out)
    }

    async fn loaded_models(&self) -> LoomResult<Vec<LoadedModel>> {
        // The OpenAI surface has no "loaded" concept; oMLX manages residency
        // itself. Reporting empty is honest rather than guessing.
        Ok(vec![])
    }

    async fn probe(&self, model: &str) -> LoomResult<CapabilityProfile> {
        let mut profile = CapabilityProfile::new("openai-compat", model);
        profile.parallelism = self.concurrency() as u32;
        profile.streaming = true;
        profile.embedding = true;

        if let Ok(models) = self.list_models().await {
            if let Some(m) = models.iter().find(|m| m.name == model) {
                profile.context_limit = m.context_limit.unwrap_or(8192);
                profile.digest = m.digest.clone().unwrap_or_default();
            }
        }
        if profile.context_limit == 0 {
            profile.context_limit = 8192;
        }

        // FR-04: probe native tool support with one minimal request. Failure to
        // probe is not proof of absence, so we assume support and say so.
        match self.probe_tools(model).await {
            Ok(true) => profile.native_tools = true,
            Ok(false) => {
                profile.native_tools = false;
                profile.degraded = true;
                profile.notes.push("模型未返回原生工具调用，改用受约束 JSON 文本协议".into());
            }
            Err(e) => {
                profile.native_tools = true;
                profile.notes.push(format!("原生工具探测未完成（{e}），按协议能力假定支持"));
            }
        }
        Ok(profile)
    }

    async fn embed(&self, model: &str, input: &[String]) -> LoomResult<Vec<Vec<f32>>> {
        let body = json!({ "model": model, "input": input });
        let resp = self
            .auth(self.client.post(self.endpoint("embeddings")))
            .json(&body)
            .send()
            .await
            .map_err(map_reqwest)?;
        let resp = ensure_ok(resp, "openai-compat").await?;
        let v: Value = resp.json().await.map_err(map_reqwest)?;
        let arr = v
            .get("data")
            .and_then(|d| d.as_array())
            .ok_or_else(|| LoomError::Backend {
                backend: "openai-compat".into(),
                message: "响应缺少 data".into(),
            })?;
        let mut out = Vec::new();
        for d in arr {
            let vec: Vec<f32> = d
                .get("embedding")
                .and_then(|e| e.as_array())
                .map(|a| a.iter().filter_map(|x| x.as_f64().map(|f| f as f32)).collect())
                .unwrap_or_default();
            out.push(vec);
        }
        Ok(out)
    }
}

impl OpenAiBackend {
    /// One tiny request with a throwaway tool. Returns whether the model
    /// actually produced a tool call (native or text protocol).
    async fn probe_tools(&self, model: &str) -> LoomResult<bool> {
        if std::env::var("LOOM_SKIP_TOOL_PROBE").map(|v| v == "1").unwrap_or(false) {
            return Err(LoomError::Internal("探测被 LOOM_SKIP_TOOL_PROBE 跳过".into()));
        }
        let req = ChatRequest {
            model: model.to_string(),
            messages: vec![Message::user("Call the ping tool with value 1. Do not explain.")],
            tools: vec![ToolSpec {
                name: "ping".into(),
                description: "Health probe".into(),
                parameters: json!({
                    "type": "object",
                    "properties": {"value": {"type": "integer"}},
                    "required": ["value"]
                }),
            }],
            max_tokens: Some(64),
            temperature: Some(0.0),
            ..Default::default()
        };
        let fut = self.chat(&req);
        let resp = match tokio::time::timeout(std::time::Duration::from_secs(45), fut).await {
            Ok(Ok(r)) => r,
            Ok(Err(e)) => return Err(e),
            Err(_) => return Err(LoomError::Timeout("工具能力探测超时".into())),
        };
        if !resp.message.tool_calls.is_empty() {
            return Ok(true);
        }
        Ok(matches!(
            normalize::from_text_protocol(&resp.message.content),
            normalize::ToolParseOutcome::Calls(_)
        ))
    }
}

fn truncate(s: &str, n: usize) -> String {
    s.chars().take(n).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn backend() -> OpenAiBackend {
        let mut cfg = BackendConfig::omlx();
        cfg.api_key = Some("k".into());
        OpenAiBackend::new(cfg, reqwest::Client::new())
    }

    #[test]
    fn endpoint_handles_v1_suffix() {
        let b = backend();
        assert!(b.endpoint("chat/completions").ends_with("/v1/chat/completions"));
        let mut cfg = BackendConfig::omlx();
        cfg.base_url = "http://x:8100".into();
        let b2 = OpenAiBackend::new(cfg, reqwest::Client::new());
        assert_eq!(b2.endpoint("models"), "http://x:8100/v1/models");
    }

    #[test]
    fn assistant_tool_calls_use_string_arguments() {
        let m = Message {
            role: Role::Assistant,
            content: String::new(),
            tool_calls: vec![ToolCall::new("read_file", json!({"path":"a"}))],
            tool_call_id: None,
            name: None,
            thinking: None,
        };
        let v = to_openai_message(&m);
        assert!(v["tool_calls"][0]["function"]["arguments"].is_string());
    }

    #[test]
    fn queue_position_counts_waiters() {
        let b = backend();
        assert_eq!(b.enter_queue(), 1);
        assert_eq!(b.enter_queue(), 2);
        b.leave_queue();
        b.leave_queue();
    }
}
