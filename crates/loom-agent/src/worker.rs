//! The model/tool loop for one plan step (FR-25..FR-28).
//!
//! This is deliberately the only place that translates a model's tool calls
//! into effects. Everything a tool may do — path checks, approvals, staging,
//! timeouts — already lives in `loom-exec`; the worker only sequences calls and
//! keeps the transcript small enough to stay inside the context budget.

use std::sync::Arc;

use async_trait::async_trait;
use loom_backend::ChatBackend;
use loom_core::event::{payload, EventKind};
use loom_core::ids::SessionId;
use loom_core::message::{ChatRequest, Message, Usage};
use loom_core::plan::PlanStep;
use loom_core::{LoomError, LoomResult};
use loom_exec::tools::{ToolContext, ToolRegistry};
use loom_exec::{StepWorker, TurnReport};
use loom_store::Db;
use serde_json::Value;
use tokio_util::sync::CancellationToken;

/// Audit sink. Tool arguments can contain whole files, so they are redacted to
/// a short preview before they touch the event log.
#[derive(Clone)]
pub struct EventSink {
    pub db: Arc<Db>,
    pub session: SessionId,
    /// Live tap: mirrors each durable event to an observer (CLI JSONL stream).
    pub tap: Option<loom_core::event::EventTap>,
}

impl EventSink {
    pub fn new(db: Arc<Db>, session: SessionId) -> Self {
        Self { db, session, tap: None }
    }

    pub fn with_tap(mut self, tap: loom_core::event::EventTap) -> Self {
        self.tap = Some(tap);
        self
    }

    fn emit(&self, kind: EventKind, payload: Value) -> Option<u64> {
        match self.db.append_event(&self.session, kind, payload) {
            Ok(e) => {
                if let Some(tap) = &self.tap {
                    tap(&e);
                }
                Some(e.seq)
            }
            Err(e) => {
                tracing::warn!(error = %e, "事件写入失败");
                None
            }
        }
    }
}

pub struct AgentWorker {
    pub backend: Arc<dyn ChatBackend>,
    pub model: String,
    pub num_ctx: u32,
    pub max_output_tokens: u32,
    pub max_tool_iterations: u32,
    pub temperature: f32,
    /// Stable persona/instructions.
    pub system: String,
    /// Per-task context: rules, retrieval, memories. Already budgeted.
    pub context: String,
    pub tools: ToolRegistry,
    pub events: Option<EventSink>,
    /// Agent-level cancellation, independent of the runner's token.
    pub cancel: CancellationToken,
    /// FR-71: user-registered lifecycle hooks.
    pub hooks: crate::hooks::HookRegistry,
}

impl AgentWorker {
    pub fn new(backend: Arc<dyn ChatBackend>, model: impl Into<String>) -> Self {
        Self {
            backend,
            model: model.into(),
            num_ctx: 32_768,
            max_output_tokens: 2_048,
            max_tool_iterations: 12,
            temperature: 0.15,
            system: default_system_prompt(),
            context: String::new(),
            tools: ToolRegistry::builtin(),
            events: None,
            cancel: CancellationToken::new(),
            hooks: crate::hooks::HookRegistry::new(),
        }
    }

    pub fn with_context(mut self, context: impl Into<String>) -> Self {
        self.context = context.into();
        self
    }

    pub fn with_system(mut self, system: impl Into<String>) -> Self {
        self.system = system.into();
        self
    }

    pub fn with_tools(mut self, tools: ToolRegistry) -> Self {
        self.tools = tools;
        self
    }

    pub fn with_events(mut self, sink: EventSink) -> Self {
        self.events = Some(sink);
        self
    }

    pub fn with_cancel(mut self, cancel: CancellationToken) -> Self {
        self.cancel = cancel;
        self
    }

    pub fn with_hooks(mut self, hooks: crate::hooks::HookRegistry) -> Self {
        self.hooks = hooks;
        self
    }

    pub fn with_limits(mut self, num_ctx: u32, max_tool_iterations: u32) -> Self {
        self.num_ctx = num_ctx;
        self.max_tool_iterations = max_tool_iterations.max(1);
        self
    }

    fn cancelled(&self, ctx: &ToolContext) -> bool {
        self.cancel.is_cancelled() || ctx.cancel.is_cancelled()
    }

    fn emit(&self, kind: EventKind, payload: Value) {
        if let Some(sink) = &self.events {
            sink.emit(kind, payload);
        }
    }
}

#[async_trait]
impl StepWorker for AgentWorker {
    async fn work(
        &self,
        step: &PlanStep,
        ctx: &ToolContext,
        feedback: Option<&str>,
    ) -> LoomResult<TurnReport> {
        let mut messages: Vec<Message> = Vec::new();
        let mut system = self.system.clone();
        if !self.context.trim().is_empty() {
            system.push_str("\n\n# 上下文\n");
            system.push_str(&self.context);
        }
        messages.push(Message::system(system));
        messages.push(Message::user(step_prompt(step, feedback)));

        let specs = self.tools.specs();
        let mut usage = Usage::default();
        let mut tool_calls = 0u32;
        let mut notes: Vec<String> = Vec::new();

        for iteration in 0..self.max_tool_iterations {
            if self.cancelled(ctx) {
                return Err(LoomError::Interrupted(format!(
                    "步骤 {} 在第 {} 轮工具调用前被取消",
                    step.id,
                    iteration + 1
                )));
            }

            let req = ChatRequest {
                model: self.model.clone(),
                messages: messages.clone(),
                tools: specs.clone(),
                temperature: Some(self.temperature),
                max_tokens: Some(self.max_output_tokens),
                stop: vec![],
                stream: false,
                num_ctx: Some(self.num_ctx),
                keep_alive: None,
                json_mode: false,
            };
            let resp = self.backend.chat(&req).await?;
            accumulate(&mut usage, &resp.usage);

            let calls = resp.message.tool_calls.clone();
            let content = resp.message.content.clone();
            let thinking = resp.message.thinking.clone();
            messages.push(Message {
                role: resp.message.role,
                content,
                tool_calls: calls.clone(),
                tool_call_id: None,
                name: None,
                thinking,
            });

            if calls.is_empty() {
                let summary = messages
                    .last()
                    .map(|m| m.content.trim().to_string())
                    .unwrap_or_default();
                // FR-71: fire after_step + on_complete hooks.
                let hctx = crate::hooks::HookContext {
                    task: step_prompt(step, None).into(),
                    ..Default::default()
                };
                let hook_result = self.hooks.fire(crate::hooks::HookKind::AfterStep, &hctx).await?;
                if let Some(note) = hook_result.note {
                    notes.push(note);
                }
                if let Some(abort) = hook_result.abort {
                    return Err(LoomError::Internal(abort));
                }
                return Ok(TurnReport { summary, tool_calls, usage, notes });
            }

            for call in calls {
                if self.cancelled(ctx) {
                    return Err(LoomError::Interrupted("工具调用被取消".into()));
                }
                tool_calls += 1;
                self.emit(
                    EventKind::ToolCall,
                    payload::tool_call(&call.name, &redact_args(&call.arguments), true),
                );

                let result = self.tools.call(&call.name, &call.arguments, ctx).await;
                match result {
                    Ok(out) => {
                        let preview: String = out.content.chars().take(400).collect();
                        self.emit(
                            EventKind::ToolResult,
                            payload::tool_result(
                                &call.name,
                                "ok",
                                &preview,
                                out.truncated,
                            ),
                        );
                        messages.push(Message::tool_result(call.id, call.name, out.content));
                    }
                    Err(LoomError::PermissionDenied(reason)) => {
                        self.emit(
                            EventKind::PermissionDenied,
                            payload::permission_denied(&call.name, &reason, None),
                        );
                        // Trust decisions are not something the model may
                        // negotiate around; the step stops here.
                        return Err(LoomError::PermissionDenied(reason));
                    }
                    Err(LoomError::Interrupted(reason)) => {
                        return Err(LoomError::Interrupted(reason));
                    }
                    Err(e) => {
                        let text = format!("工具失败：{e}\n修正参数后重试，或换用其它工具。");
                        self.emit(
                            EventKind::ToolResult,
                            payload::tool_result(&call.name, "error", &text, false),
                        );
                        notes.push(text.clone());
                        messages.push(Message::tool_result(call.id, call.name, text));
                    }
                }
            }
        }

        Err(LoomError::Verify(format!(
            "步骤 {} 在 {} 轮工具调用内没有收敛，已停止；请把任务拆小",
            step.id, self.max_tool_iterations
        )))
    }
}

fn accumulate(total: &mut Usage, u: &Usage) {
    total.prompt_tokens += u.prompt_tokens;
    total.completion_tokens += u.completion_tokens;
    total.total_tokens += u.total_tokens;
    total.thinking_tokens += u.thinking_tokens;
    total.seconds += u.seconds;
    total.peak_mem_mb = total.peak_mem_mb.max(u.peak_mem_mb);
    if total.time_to_first_token_ms.is_none() {
        total.time_to_first_token_ms = u.time_to_first_token_ms;
    }
    if let (Some(a), Some(b)) = (total.queue_position, u.queue_position) {
        total.queue_position = Some(a.max(b));
    } else if total.queue_position.is_none() {
        total.queue_position = u.queue_position;
    }
}

fn step_prompt(step: &PlanStep, feedback: Option<&str>) -> String {
    let mut p = format!("当前步骤：{}\n", step.goal);
    if !step.files.is_empty() {
        p.push_str(&format!("涉及文件：{}\n", step.files.join(", ")));
    }
    p.push_str(&format!("验收命令：{}\n", step.verify.join(" && ")));
    p.push_str(
        "要求：\n\
         1. 只通过工具读写文件；不要描述你打算怎么做，直接做。\n\
         2. 只改与当前步骤有关的文件，不要顺手重构。\n\
         3. 完成后用一句话总结改了什么。\n",
    );
    if let Some(f) = feedback {
        p.push_str("\n上一轮验证失败，必须先修复这些问题再继续：\n");
        p.push_str(f);
        p.push('\n');
    }
    p
}

/// Tool arguments can be megabytes (whole-file writes). The event log keeps a
/// short preview plus a length, which is enough to audit *what* was called
/// without duplicating the repository into the log.
fn redact_args(args: &Value) -> Value {
    const LIMIT: usize = 200;
    fn shrink(v: &Value) -> Value {
        match v {
            Value::String(s) if s.chars().count() > LIMIT => {
                let preview: String = s.chars().take(LIMIT).collect();
                Value::String(format!("{preview}…[{} 字符]", s.chars().count()))
            }
            Value::Array(a) => Value::Array(a.iter().map(shrink).collect()),
            Value::Object(o) => {
                Value::Object(o.iter().map(|(k, v)| (k.clone(), shrink(v))).collect())
            }
            other => other.clone(),
        }
    }
    shrink(args)
}

/// System prompt for tool-less one-shot queries (`loom ask`).
/// Deliberately omits the tool-first workflow: without tool access the
/// model would spend its entire budget reasoning about tools it cannot call.
pub fn ask_system_prompt() -> String {
    "你是 Loom，一个本地模型驱动的编程智能体。直接回答用户的问题，简洁、准确。\n\
     不要编造不确定的内容；不确定时说明依据。\n\
     输出用中文。"
        .to_string()
}

pub fn default_system_prompt() -> String {
    "你是 Loom，一个本地模型驱动的编程智能体。\n\
     工作方式：先用工具阅读相关代码，再修改，改完依赖验证命令确认。\n\
     约束：\n\
     - 不要编造文件内容；不确定就先读。\n\
     - 不要写入仓库之外的路径。\n\
     - 网络默认关闭；需要网络时说明原因，而不是绕过限制。\n\
     - 工具失败时读错误信息并修正，不要重复同一个失败调用。\n\
     - 输出用中文，简洁。"
        .to_string()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::mock::{reply, MockBackend};
    use loom_core::plan::PlanStep;
    use loom_core::trust::{TrustLevel, TrustPolicy};
    use loom_exec::txn::Transaction;
    use std::sync::Arc;

    fn fixture() -> (tempfile::TempDir, ToolContext) {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.txt"), "hello\n").unwrap();
        let txn = Transaction::begin(d.path(), "t").unwrap();
        let trust = TrustPolicy { level: TrustLevel::L3, ..Default::default() };
        let ctx = ToolContext::new(d.path(), trust, txn);
        (d, ctx)
    }

    fn step() -> PlanStep {
        PlanStep::new("修改 a.txt")
            .with_files(vec!["a.txt".into()])
            .with_verify(vec!["true".into()])
    }

    fn db() -> Arc<Db> {
        Arc::new(Db::open_in_memory().unwrap())
    }

    #[tokio::test]
    async fn executes_tool_then_returns_summary() {
        let (d, ctx) = fixture();
        let backend = Arc::new(MockBackend::new(vec![
            Ok(reply(
                "",
                vec![loom_core::message::ToolCall::new(
                    "write_file",
                    serde_json::json!({"path": "a.txt", "content": "bye\n"}),
                )],
            )),
            Ok(reply("已改写 a.txt", vec![])),
        ]));
        let worker = AgentWorker::new(backend.clone(), "m");
        let report = worker.work(&step(), &ctx, None).await.unwrap();
        assert_eq!(report.summary, "已改写 a.txt");
        assert_eq!(report.tool_calls, 1);
        assert_eq!(report.usage.prompt_tokens, 20, "usage is summed across turns");
        // The write is staged, not applied.
        assert_eq!(std::fs::read_to_string(d.path().join("a.txt")).unwrap(), "hello\n");
        let txn = ctx.txn.lock().unwrap();
        assert_eq!(txn.changed_paths(), vec!["a.txt".to_string()]);
    }

    #[tokio::test]
    async fn repair_feedback_is_in_the_user_message() {
        let (_d, ctx) = fixture();
        let backend = Arc::new(MockBackend::new(vec![Ok(reply("done", vec![]))]));
        let worker = AgentWorker::new(backend.clone(), "m");
        worker.work(&step(), &ctx, Some("error[E1]: boom")).await.unwrap();
        let seen = backend.calls();
        assert!(seen[0].messages[1].content.contains("E1"));
        assert!(seen[0].messages[1].content.contains("必须先修复"));
    }

    #[tokio::test]
    async fn tool_errors_are_returned_to_the_model_not_fatal() {
        let (_d, ctx) = fixture();
        let backend = Arc::new(MockBackend::new(vec![
            Ok(reply(
                "",
                vec![loom_core::message::ToolCall::new("no_such_tool", serde_json::json!({}))],
            )),
            Ok(reply("改用 read_file", vec![])),
        ]));
        let worker = AgentWorker::new(backend, "m");
        let report = worker.work(&step(), &ctx, None).await.unwrap();
        assert_eq!(report.summary, "改用 read_file");
        assert!(report.notes.iter().any(|n| n.contains("未知工具")));
    }

    #[tokio::test]
    async fn permission_denial_aborts_the_step() {
        let (_d, ctx) = fixture();
        let backend = Arc::new(MockBackend::new(vec![Ok(reply(
            "",
            vec![loom_core::message::ToolCall::new(
                "write_file",
                serde_json::json!({"path": "../outside.txt", "content": "x"}),
            )],
        ))]));
        let worker = AgentWorker::new(backend, "m");
        let err = worker.work(&step(), &ctx, None).await.unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[tokio::test]
    async fn cancellation_before_a_turn_is_an_interrupt() {
        let (_d, ctx) = fixture();
        let backend = Arc::new(MockBackend::new(vec![]));
        let worker = AgentWorker::new(backend, "m");
        worker.cancel.cancel();
        let err = worker.work(&step(), &ctx, None).await.unwrap_err();
        assert!(matches!(err, LoomError::Interrupted(_)));
    }

    #[tokio::test]
    async fn runaway_tool_loop_stops_at_the_limit() {
        let (_d, ctx) = fixture();
        let loop_call = || {
            Ok(reply(
                "",
                vec![loom_core::message::ToolCall::new(
                    "read_file",
                    serde_json::json!({"path": "a.txt"}),
                )],
            ))
        };
        let backend = Arc::new(MockBackend::new(vec![loop_call(), loop_call(), loop_call()]));
        let worker = AgentWorker::new(backend, "m").with_limits(4096, 3);
        let err = worker.work(&step(), &ctx, None).await.unwrap_err();
        assert!(matches!(err, LoomError::Verify(_)));
        assert!(err.to_string().contains("3 轮"));
    }

    #[tokio::test]
    async fn tool_calls_are_audited_without_dumping_file_contents() {
        let (d, ctx) = fixture();
        let db = db();
        let session = SessionId::from("s-audit");
        db.insert_session(&loom_store::SessionRow {
            id: session.clone(),
            parent_id: None,
            repo_path: d.path().display().to_string(),
            model: "m".into(),
            trust_level: "L3".into(),
            budget: 100.0,
            status: "running".into(),
            name: None,
            started_at: loom_core::util::now_rfc3339(),
            ended_at: None,
        })
        .unwrap();

        let big = "x".repeat(5000);
        let backend = Arc::new(MockBackend::new(vec![
            Ok(reply(
                "",
                vec![loom_core::message::ToolCall::new(
                    "write_file",
                    serde_json::json!({"path": "a.txt", "content": big}),
                )],
            )),
            Ok(reply("done", vec![])),
        ]));
        let worker = AgentWorker::new(backend, "m")
            .with_events(EventSink::new(db.clone(), session.clone()));
        worker.work(&step(), &ctx, None).await.unwrap();

        let events = db.load_events(&session).unwrap();
        let call = events.iter().find(|e| e.kind == EventKind::ToolCall).unwrap();
        let logged = call.payload.get("args").unwrap().to_string();
        assert!(logged.len() < 600, "arguments must be redacted: {}", logged.len());
        assert!(logged.contains("5000 字符"));
        assert!(!logged.contains(&"x".repeat(1000)));
    }

    #[test]
    fn redaction_recurses_but_keeps_short_strings() {
        let v = serde_json::json!({"p": "a.txt", "c": "y".repeat(1000)});
        let r = redact_args(&v);
        assert_eq!(r["p"], "a.txt");
        assert!(r["c"].as_str().unwrap().contains("1000 字符"));
    }

    #[test]
    fn default_prompt_states_offline_and_sandbox_rules() {
        let p = default_system_prompt();
        assert!(p.contains("网络默认关闭"));
        assert!(p.contains("仓库之外"));
    }

    #[test]
    fn tool_specs_are_available_for_child_subsetting() {
        let specs: Vec<loom_core::message::ToolSpec> = ToolRegistry::builtin().specs();
        assert!(specs.iter().any(|s| s.name == "apply_patch"));
    }
}
