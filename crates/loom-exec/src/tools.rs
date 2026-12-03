//! Tool registry (FR-26).
//!
//! A tool declares everything the kernel needs to make a safety decision:
//! parameter schema, idempotency, side-effect level, timeout and output cap.
//! Adding a read-only tool is one struct plus one `register` line; the core
//! loop never learns its name.

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};

use async_trait::async_trait;
use loom_core::message::ToolSpec;
use loom_core::trust::{ActionContext, ActionKind, Decision, TrustLevel, TrustPolicy};
use loom_core::util::{truncate_tokens, TokenEstimator};
use loom_core::{LoomError, LoomResult};
use serde::{Deserialize, Serialize};
use serde_json::{json, Value};
use tokio_util::sync::CancellationToken;

use crate::patch;
use crate::sandbox::{self, CommandPolicy, PathPolicy};
use crate::txn::Transaction;

/// A request the interactive layer may put to the user. Kept as a trait so the
/// execution kernel never depends on a terminal (FR-28's "询问" state).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ApprovalRequest {
    pub action: String,
    pub detail: String,
    pub risk: String,
    /// The path or command being approved, for the audit log.
    pub subject: String,
}

#[async_trait]
pub trait Approver: Send + Sync {
    /// `true` means the user approved this one action.
    async fn approve(&self, request: &ApprovalRequest) -> bool;
}


#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SideEffect {
    None,
    Write,
    Exec,
    Network,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ToolMeta {
    pub name: String,
    pub idempotent: bool,
    pub side_effect: SideEffect,
    pub timeout_s: u64,
    pub output_cap_tokens: u64,
}

impl ToolMeta {
    pub fn read_only(name: &str) -> Self {
        Self { name: name.into(), idempotent: true, side_effect: SideEffect::None, timeout_s: 30, output_cap_tokens: 8000 }
    }

    pub fn writes(name: &str) -> Self {
        Self { name: name.into(), idempotent: false, side_effect: SideEffect::Write, timeout_s: 30, output_cap_tokens: 8000 }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct ToolOutput {
    pub content: String,
    pub truncated: bool,
    #[serde(default)]
    pub data: Option<Value>,
}

impl ToolOutput {
    pub fn text(s: impl Into<String>) -> Self {
        Self { content: s.into(), truncated: false, data: None }
    }
}

pub struct ToolContext {
    pub root: PathBuf,
    pub paths: PathPolicy,
    pub commands: CommandPolicy,
    pub trust: TrustPolicy,
    pub txn: Arc<Mutex<Transaction>>,
    pub cancel: CancellationToken,
    /// Set by the runner after the user confirms a write or a command.
    pub write_approved: bool,
    pub command_approved: bool,
    /// `None` in non-interactive runs: then `Ask` is treated as a refusal.
    pub approver: Option<Arc<dyn Approver>>,
}

impl ToolContext {
    pub fn new(root: impl Into<PathBuf>, trust: TrustPolicy, txn: Transaction) -> Self {
        let root = root.into();
        // Match the policy's canonical form so `strip_prefix` yields a
        // repository-relative path on platforms where the temp dir is a symlink
        // (macOS `/var` -> `/private/var`).
        let root = std::fs::canonicalize(&root).unwrap_or(root);
        let paths = PathPolicy::repo(&root);
        Self {
            root,
            paths,
            commands: CommandPolicy::default(),
            trust,
            txn: Arc::new(Mutex::new(txn)),
            cancel: CancellationToken::new(),
            write_approved: false,
            command_approved: false,
            approver: None,
        }
    }

    async fn require_write(&self, path: &str) -> LoomResult<PathBuf> {
        let decision = self.trust.decide(ActionKind::Write, &ActionContext::default());
        if decision == Decision::Allow {
            return self.paths.check(path, true);
        }
        if decision == Decision::Ask {
            if self.write_approved {
                return self.paths.check(path, true);
            }
            if let Some(a) = &self.approver {
                let ok = a
                    .approve(&ApprovalRequest {
                        action: "write".into(),
                        detail: format!("写入 {path}"),
                        risk: format!("当前信任级别 {}，写操作需要确认", self.trust.level),
                        subject: path.to_string(),
                    })
                    .await;
                if ok {
                    return self.paths.check(path, true);
                }
                return Err(LoomError::PermissionDenied(format!("用户拒绝写入 {path}")));
            }
        }
        Err(LoomError::PermissionDenied(format!(
            "写入 {path} 需要确认（当前 {}）",
            self.trust.level
        )))
    }

    fn txn(&self) -> LoomResult<std::sync::MutexGuard<'_, Transaction>> {
        self.txn.lock().map_err(|_| LoomError::Internal("事务锁中毒".into()))
    }
}

#[async_trait]
pub trait Tool: Send + Sync {
    fn meta(&self) -> ToolMeta;
    fn spec(&self) -> ToolSpec;
    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput>;
}

#[derive(Default)]
pub struct ToolRegistry {
    tools: HashMap<String, Arc<dyn Tool>>,
}

impl ToolRegistry {
    /// The default set. Every registration is one line; the core loop only
    /// knows `Tool`.
    pub fn builtin() -> Self {
        let mut r = Self::default();
        r.register(Arc::new(ReadFile));
        r.register(Arc::new(ListDir));
        r.register(Arc::new(Search));
        r.register(Arc::new(WriteFile));
        r.register(Arc::new(DeleteFile));
        r.register(Arc::new(ApplyPatchTool));
        r.register(Arc::new(RunCommandTool));
        r.register(Arc::new(GitDiff));
        r
    }

    pub fn register(&mut self, tool: Arc<dyn Tool>) {
        self.tools.insert(tool.meta().name.clone(), tool);
    }

    pub fn get(&self, name: &str) -> Option<Arc<dyn Tool>> {
        self.tools.get(name).cloned()
    }

    pub fn names(&self) -> Vec<String> {
        let mut v: Vec<String> = self.tools.keys().cloned().collect();
        v.sort();
        v
    }

    pub fn specs(&self) -> Vec<ToolSpec> {
        let mut v: Vec<ToolSpec> = self.tools.values().map(|t| t.spec()).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    pub fn metas(&self) -> Vec<ToolMeta> {
        let mut v: Vec<ToolMeta> = self.tools.values().map(|t| t.meta()).collect();
        v.sort_by(|a, b| a.name.cmp(&b.name));
        v
    }

    pub async fn call(&self, name: &str, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let tool = self
            .get(name)
            .ok_or_else(|| LoomError::NotFound(format!("未知工具 {name}")))?;
        let out = tool.call(args, ctx).await?;
        let cap = tool.meta().output_cap_tokens;
        let (content, cut) = truncate_tokens(&out.content, cap, &TokenEstimator::default());
        Ok(ToolOutput { content, truncated: out.truncated || cut, data: out.data })
    }
}

fn arg_str<'a>(args: &'a Value, key: &str) -> LoomResult<&'a str> {
    args.get(key)
        .and_then(|v| v.as_str())
        .ok_or_else(|| LoomError::Tool { tool: "args".into(), message: format!("缺少字符串参数 {key}") })
}

fn arg_usize(args: &Value, key: &str, default: usize) -> usize {
    args.get(key).and_then(|v| v.as_u64()).map(|v| v as usize).unwrap_or(default)
}

// ---------------------------------------------------------------- external tool
// FR-65: a tool defined in `.loom/config.toml` as a command to run.
// The model supplies JSON args; the runner executes the command in the
// sandbox and returns stdout as the tool output.

pub struct ExternalTool {
    name: String,
    description: String,
    command: Vec<String>,
    timeout_s: u64,
    output_cap: u64,
}

impl ExternalTool {
    /// Build from a JSON definition object.
    /// Expected shape: `{"name":"lint","description":"...","command":["cargo","clippy"],"timeout_s":60}`
    pub fn from_def(def: &Value) -> Option<Self> {
        let name = def.get("name")?.as_str()?.to_string();
        let description = def
            .get("description")
            .and_then(|v| v.as_str())
            .unwrap_or("")
            .to_string();
        let command: Vec<String> = def
            .get("command")?
            .as_array()?
            .iter()
            .filter_map(|v| v.as_str().map(String::from))
            .collect();
        if command.is_empty() {
            return None;
        }
        let timeout_s = def
            .get("timeout_s")
            .and_then(|v| v.as_u64())
            .unwrap_or(60);
        let output_cap = def
            .get("output_cap_tokens")
            .and_then(|v| v.as_u64())
            .unwrap_or(8000);
        Some(Self { name, description, command, timeout_s, output_cap })
    }
}

#[async_trait]
impl Tool for ExternalTool {
    fn meta(&self) -> ToolMeta {
        // External tools are treated as Exec (they run arbitrary commands).
        ToolMeta {
            name: self.name.clone(),
            idempotent: false,
            side_effect: SideEffect::Exec,
            timeout_s: self.timeout_s,
            output_cap_tokens: self.output_cap,
        }
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: self.name.clone(),
            description: self.description.clone(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "args": {
                        "type": "array",
                        "items": {"type": "string"},
                        "description": "Extra arguments appended to the command"
                    }
                }
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        // Require command approval (trust gate). Pass the command so the
        // whitelist check can match it at L3.
        let cmd_preview = self.command.first().map(|s| s.as_str()).unwrap_or(&self.name);
        let actx = ActionContext {
            command: Some(cmd_preview.to_string()),
            ..Default::default()
        };
        let decision = ctx.trust.decide(ActionKind::Exec, &actx);
        if decision == Decision::Deny {
            return Err(LoomError::PermissionDenied(format!(
                "外部工具 {} 需要命令批准（当前 {}）",
                self.name, ctx.trust.level
            )));
        }
        if decision == Decision::Ask && !ctx.command_approved {
            if let Some(a) = &ctx.approver {
                let ok = a
                    .approve(&ApprovalRequest {
                        action: "exec".into(),
                        detail: format!("运行外部工具 {}", self.name),
                        risk: format!("当前信任级别 {}，命令需要确认", ctx.trust.level),
                        subject: self.name.clone(),
                    })
                    .await;
                if !ok {
                    return Err(LoomError::PermissionDenied(format!("用户拒绝运行 {}", self.name)));
                }
            } else {
                return Err(LoomError::PermissionDenied(format!(
                    "外部工具 {} 需要确认（当前 {}）",
                    self.name, ctx.trust.level
                )));
            }
        }

        let mut full_cmd = self.command.clone();
        if let Some(extra) = args.get("args").and_then(|v| v.as_array()) {
            for a in extra {
                if let Some(s) = a.as_str() {
                    full_cmd.push(s.to_string());
                }
            }
        }

        let cmd_str = shell_quote(&full_cmd);
        let out = sandbox::execute_env(
            &ctx.root,
            &cmd_str,
            self.timeout_s,
            self.output_cap,
            ctx.cancel.clone(),
            &[],
        )
        .await
        .map_err(|e| LoomError::Tool { tool: self.name.clone(), message: e.to_string() })?;

        Ok(ToolOutput {
            content: out.stdout,
            truncated: out.truncated,
            data: None,
        })
    }
}

/// Join argv into a shell command string (each element is quoted).
fn shell_quote(argv: &[String]) -> String {
    argv.iter()
        .map(|a| {
            if a.contains(char::is_whitespace) || a.contains('\'') {
                format!("'{}'", a.replace('\'', "'\\''"))
            } else {
                a.clone()
            }
        })
        .collect::<Vec<_>>()
        .join(" ")
}

/// Build a [`ToolRegistry`] from builtins + external definitions, applying
/// the optional `enabled` whitelist.
pub fn build_registry(enabled: &[String], external_defs: &[Value]) -> ToolRegistry {
    let mut reg = ToolRegistry::builtin();
    // Apply whitelist: if non-empty, remove builtins not in the list.
    if !enabled.is_empty() {
        let keep: Vec<String> = enabled.to_vec();
        let all = reg.names();
        for name in all {
            if !keep.contains(&name) {
                reg.tools.remove(&name);
            }
        }
    }
    // Register external tools.
    for def in external_defs {
        if let Some(tool) = ExternalTool::from_def(def) {
            reg.register(Arc::new(tool));
        }
    }
    reg
}

// ---------------------------------------------------------------- read_file

pub struct ReadFile;

#[async_trait]
impl Tool for ReadFile {
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only("read_file")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "read_file".into(),
            description: "读取仓库内文件，返回带行号的内容。大文件必须用 offset/limit 分段读取。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "仓库相对路径"},
                    "offset": {"type": "integer", "description": "起始行，1 起"},
                    "limit": {"type": "integer", "description": "最多读取行数，默认 400"}
                },
                "required": ["path"]
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let rel = arg_str(args, "path")?;
        let path = ctx.paths.check(rel, false)?;
        // A file written earlier in this same step lives only in the
        // transaction until verification passes; reading the disk would show
        // the model stale content and invite contradictory edits.
        let rel_norm = path.strip_prefix(&ctx.root).unwrap_or(&path).to_string_lossy().replace('\\', "/");
        let staged = {
            let txn = ctx.txn()?;
            txn.current_content(&rel_norm)?
        };
        let text = match staged {
            Some(t) => t,
            None => std::fs::read_to_string(&path).map_err(|e| LoomError::Tool {
                tool: "read_file".into(),
                message: format!("{rel}: {e}"),
            })?,
        };
        let offset = arg_usize(args, "offset", 1).max(1);
        let limit = arg_usize(args, "limit", 400).clamp(1, 4000);
        let lines: Vec<&str> = text.lines().collect();
        let start = (offset - 1).min(lines.len());
        let end = (start + limit).min(lines.len());
        let mut out = String::new();
        for (i, line) in lines[start..end].iter().enumerate() {
            out.push_str(&format!("{:>6}\t{}\n", start + i + 1, line));
        }
        let truncated = end < lines.len();
        if truncated {
            out.push_str(&format!(
                "\n[共 {} 行，已显示 {}-{}；用 offset={} 继续]",
                lines.len(),
                start + 1,
                end,
                end + 1
            ));
        }
        Ok(ToolOutput { content: out, truncated, data: Some(json!({"lines": lines.len()})) })
    }
}

// ---------------------------------------------------------------- list_dir

pub struct ListDir;

#[async_trait]
impl Tool for ListDir {
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only("list_dir")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "list_dir".into(),
            description: "列出目录内容，跳过 .git 与构建产物。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string", "description": "仓库相对路径，默认 ."},
                    "depth": {"type": "integer", "description": "递归深度，默认 1"}
                }
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let rel = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let depth = arg_usize(args, "depth", 1).clamp(1, 4);
        let dir = ctx.paths.check(rel, false)?;
        if !dir.is_dir() {
            return Err(LoomError::NotFound(format!("{rel} 不是目录")));
        }
        let mut out = String::new();
        let mut count = 0usize;
        walk(&dir, &ctx.root, depth, 0, &mut |p, is_dir| {
            count += 1;
            let rel = p.strip_prefix(&ctx.root).unwrap_or(p).to_string_lossy().replace('\\', "/");
            out.push_str(&format!("{}{}\n", rel, if is_dir { "/" } else { "" }));
            count < 500
        });
        Ok(ToolOutput::text(out))
    }
}

fn walk(dir: &std::path::Path, root: &std::path::Path, max_depth: usize, depth: usize, f: &mut impl FnMut(&std::path::Path, bool) -> bool) {
    if depth >= max_depth {
        return;
    }
    let Ok(entries) = std::fs::read_dir(dir) else { return };
    let mut entries: Vec<_> = entries.flatten().collect();
    entries.sort_by_key(|e| e.file_name());
    for e in entries {
        let name = e.file_name().to_string_lossy().to_string();
        if matches!(name.as_str(), ".git" | ".loom" | "node_modules" | "target" | "dist" | "__pycache__") {
            continue;
        }
        let path = e.path();
        let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
        if !f(&path, is_dir) {
            return;
        }
        if is_dir {
            walk(&path, root, max_depth, depth + 1, f);
        }
    }
}

// ---------------------------------------------------------------- search

pub struct Search;

#[async_trait]
impl Tool for Search {
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only("search")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "search".into(),
            description: "在仓库内做大小写不敏感的文本搜索，返回 路径:行号:内容。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "query": {"type": "string"},
                    "path": {"type": "string", "description": "限定子目录"},
                    "max_results": {"type": "integer", "description": "默认 80"}
                },
                "required": ["query"]
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let query = arg_str(args, "query")?.to_lowercase();
        if query.is_empty() {
            return Ok(ToolOutput::text(""));
        }
        let base = args.get("path").and_then(|v| v.as_str()).unwrap_or(".");
        let base = ctx.paths.check(base, false)?;
        let max = arg_usize(args, "max_results", 80).clamp(1, 500);

        let mut out = String::new();
        let mut hits = 0usize;
        let mut truncated = false;

        for entry in ignore::WalkBuilder::new(&base)
            .hidden(false)
            .git_ignore(true)
            .git_global(false)
            .git_exclude(true)
            .filter_entry(|e| {
                let n = e.file_name().to_string_lossy().to_string();
                !matches!(n.as_str(), ".git" | ".loom" | "node_modules" | "target" | "dist")
            })
            .build()
            .flatten()
        {
            if hits >= max {
                truncated = true;
                break;
            }
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = entry.metadata() else { continue };
            if meta.len() > 2 * 1024 * 1024 {
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else { continue };
            if bytes[..bytes.len().min(4096)].contains(&0) {
                continue;
            }
            let text = String::from_utf8_lossy(&bytes);
            let rel = path.strip_prefix(&ctx.root).unwrap_or(path).to_string_lossy().replace('\\', "/");
            for (i, line) in text.lines().enumerate() {
                if line.to_lowercase().contains(&query) {
                    out.push_str(&format!("{}:{}: {}\n", rel, i + 1, line.trim().chars().take(200).collect::<String>()));
                    hits += 1;
                    if hits >= max {
                        truncated = true;
                        break;
                    }
                }
            }
        }

        if hits == 0 {
            out.push_str("未找到匹配");
        }
        Ok(ToolOutput { content: out, truncated, data: Some(json!({"hits": hits})) })
    }
}

// ---------------------------------------------------------------- write_file

pub struct WriteFile;

#[async_trait]
impl Tool for WriteFile {
    fn meta(&self) -> ToolMeta {
        ToolMeta::writes("write_file")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "write_file".into(),
            description: "将完整内容写入仓库内文件。先暂存，步骤验证通过后原子提交；失败可回滚。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "path": {"type": "string"},
                    "content": {"type": "string"}
                },
                "required": ["path", "content"]
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let rel = arg_str(args, "path")?;
        let content = arg_str(args, "content")?;
        let abs = ctx.require_write(rel).await?;
        let rel_norm = abs.strip_prefix(&ctx.root).unwrap_or(&abs).to_string_lossy().replace('\\', "/");
        ctx.txn()?.stage_write(&rel_norm, content)?;
        Ok(ToolOutput::text(format!("已暂存 {rel_norm}（{} 字节），等待步骤提交", content.len())))
    }
}

// ---------------------------------------------------------------- delete_file

pub struct DeleteFile;

#[async_trait]
impl Tool for DeleteFile {
    fn meta(&self) -> ToolMeta {
        ToolMeta::writes("delete_file")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "delete_file".into(),
            description: "删除仓库内文件（暂存，验证通过后提交）。".into(),
            parameters: json!({
                "type": "object",
                "properties": {"path": {"type": "string"}},
                "required": ["path"]
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let rel = arg_str(args, "path")?;
        let abs = ctx.require_write(rel).await?;
        let rel_norm = abs.strip_prefix(&ctx.root).unwrap_or(&abs).to_string_lossy().replace('\\', "/");
        ctx.txn()?.stage_delete(&rel_norm)?;
        Ok(ToolOutput::text(format!("已暂存删除 {rel_norm}")))
    }
}

// ---------------------------------------------------------------- apply_patch

pub struct ApplyPatchTool;

#[async_trait]
impl Tool for ApplyPatchTool {
    fn meta(&self) -> ToolMeta {
        ToolMeta::writes("apply_patch")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "apply_patch".into(),
            description: "应用统一差异补丁。行号漂移或上下文冲突时整份拒绝，不做模糊匹配。".into(),
            parameters: json!({
                "type": "object",
                "properties": {"patch": {"type": "string"}},
                "required": ["patch"]
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let text = arg_str(args, "patch")?;
        let set = patch::parse(text).map_err(|e| LoomError::Tool { tool: "apply_patch".into(), message: e.to_string() })?;
        // Approvals are awaited before the transaction lock is taken, so the
        // lock is never held across an interactive prompt.
        let mut targets = Vec::new();
        for f in &set.files {
            let abs = ctx.require_write(&f.path).await?;
            let rel = abs.strip_prefix(&ctx.root).unwrap_or(&abs).to_string_lossy().replace('\\', "/");
            targets.push(rel);
        }
        let mut applied = Vec::new();
        let mut txn = ctx.txn()?;
        for (f, rel) in set.files.iter().zip(targets) {
            let original = txn.current_content(&rel)?.unwrap_or_default();
            let new = patch::apply_to_content(&f.path, &original, f)
                .map_err(|e| LoomError::Tool { tool: "apply_patch".into(), message: e.to_string() })?;
            txn.stage_write(&rel, &new)?;
            applied.push(rel);
        }
        Ok(ToolOutput::text(format!("已应用补丁：{}", applied.join(", "))))
    }
}

// ---------------------------------------------------------------- run_command

pub struct RunCommandTool;

#[async_trait]
impl Tool for RunCommandTool {
    fn meta(&self) -> ToolMeta {
        ToolMeta {
            name: "run_command".into(),
            idempotent: false,
            side_effect: SideEffect::Exec,
            timeout_s: 120,
            output_cap_tokens: 8000,
        }
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "run_command".into(),
            description: "在仓库根目录运行 shell 命令。网络默认关闭，单命令默认 120 秒超时，输出截断 8k token。".into(),
            parameters: json!({
                "type": "object",
                "properties": {
                    "command": {"type": "string"},
                    "timeout_s": {"type": "integer", "description": "默认 120"}
                },
                "required": ["command"]
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let cmd = arg_str(args, "command")?;
        let timeout = args
            .get("timeout_s")
            .and_then(|v| v.as_u64())
            .unwrap_or(self.meta().timeout_s)
            .min(600);
        let decision = ctx.commands.decide(&ctx.trust, cmd);
        let approved = if decision == Decision::Ask && !ctx.command_approved {
            match &ctx.approver {
                Some(a) => {
                    a.approve(&ApprovalRequest {
                        action: "exec".into(),
                        detail: format!("运行命令：{cmd}"),
                        risk: ctx.commands.explain(&ctx.trust, cmd),
                        subject: cmd.to_string(),
                    })
                    .await
                }
                None => false,
            }
        } else {
            true
        };
        let outcome = match decision {
            Decision::Allow => {
                sandbox::execute(&ctx.root, cmd, timeout, self.meta().output_cap_tokens, ctx.cancel.clone()).await?
            }
            Decision::Ask if ctx.command_approved || approved => {
                sandbox::execute(&ctx.root, cmd, timeout, self.meta().output_cap_tokens, ctx.cancel.clone()).await?
            }
            Decision::Ask => {
                return Err(LoomError::PermissionDenied(format!(
                    "命令需要确认：{cmd}（{}）",
                    ctx.commands.explain(&ctx.trust, cmd)
                )))
            }
            Decision::Deny => {
                return Err(LoomError::PermissionDenied(format!(
                    "命令被拒绝：{cmd}（{}）",
                    ctx.commands.explain(&ctx.trust, cmd)
                )))
            }
        };
        let mut content = outcome.combined();
        if content.is_empty() {
            content = format!("(无输出，退出码 {:?})", outcome.exit_code);
        }
        Ok(ToolOutput {
            content,
            truncated: outcome.truncated,
            data: Some(json!({
                "exit_code": outcome.exit_code,
                "timed_out": outcome.timed_out,
                "duration_ms": outcome.duration_ms
            })),
        })
    }
}

// ---------------------------------------------------------------- git_diff

pub struct GitDiff;

#[async_trait]
impl Tool for GitDiff {
    fn meta(&self) -> ToolMeta {
        ToolMeta::read_only("git_diff")
    }

    fn spec(&self) -> ToolSpec {
        ToolSpec {
            name: "git_diff".into(),
            description: "查看当前工作区改动（git diff）。".into(),
            parameters: json!({
                "type": "object",
                "properties": {"staged": {"type": "boolean"}}
            }),
        }
    }

    async fn call(&self, args: &Value, ctx: &ToolContext) -> LoomResult<ToolOutput> {
        let staged = args.get("staged").and_then(|v| v.as_bool()).unwrap_or(false);
        let cmd = if staged { "git diff --cached" } else { "git diff" };
        let out = sandbox::execute(&ctx.root, cmd, 30, 8000, ctx.cancel.clone()).await?;
        let mut content = out.combined();
        if content.trim().is_empty() {
            content = "工作区无改动".into();
        }
        Ok(ToolOutput { content, truncated: out.truncated, data: None })
    }
}

/// FR-32: a child may only receive a subset of the parent's tools. The check is
/// here so no caller can forget it.
pub fn subset_ok(parent: &[String], child: &[String]) -> bool {
    child.iter().all(|c| parent.iter().any(|p| p == c))
}

pub fn trust_allows_tools(trust: TrustLevel) -> bool {
    !matches!(trust, TrustLevel::L0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::txn::Transaction;
    use loom_core::trust::TrustLevel;

    fn ctx(dir: &std::path::Path, level: TrustLevel) -> ToolContext {
        let trust = TrustPolicy { level, ..Default::default() };
        let txn = Transaction::begin(dir, "t").unwrap();
        ToolContext::new(dir, trust, txn)
    }

    fn fixture() -> tempfile::TempDir {
        let d = tempfile::tempdir().unwrap();
        std::fs::write(d.path().join("a.rs"), "fn alpha() {}\nfn beta() {}\n").unwrap();
        d
    }

    #[tokio::test]
    async fn read_file_numbers_lines() {
        let d = fixture();
        let c = ctx(d.path(), TrustLevel::L1);
        let out = ToolRegistry::builtin()
            .call("read_file", &json!({"path": "a.rs", "limit": 1}), &c)
            .await
            .unwrap();
        assert!(out.content.contains("1\tfn alpha"));
        assert!(out.truncated);
    }

    #[tokio::test]
    async fn read_outside_repo_is_denied() {
        let d = fixture();
        let c = ctx(d.path(), TrustLevel::L1);
        let err = ToolRegistry::builtin()
            .call("read_file", &json!({"path": "../etc/passwd"}), &c)
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[tokio::test]
    async fn write_requires_confirmation_at_l1_and_is_staged() {
        let d = fixture();
        let mut c = ctx(d.path(), TrustLevel::L1);
        let reg = ToolRegistry::builtin();
        let err = reg
            .call("write_file", &json!({"path": "a.rs", "content": "new"}), &c)
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));

        c.write_approved = true;
        reg.call("write_file", &json!({"path": "a.rs", "content": "new\n"}), &c)
            .await
            .unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("a.rs")).unwrap(), "fn alpha() {}\nfn beta() {}\n");
        c.txn.lock().unwrap().commit().unwrap();
        assert_eq!(std::fs::read_to_string(d.path().join("a.rs")).unwrap(), "new\n");
    }

    #[tokio::test]
    async fn l0_cannot_write_even_when_approved() {
        let d = fixture();
        let mut c = ctx(d.path(), TrustLevel::L0);
        c.write_approved = true;
        let err = ToolRegistry::builtin()
            .call("write_file", &json!({"path": "a.rs", "content": "x"}), &c)
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[tokio::test]
    async fn apply_patch_rejects_drift_through_tool() {
        let d = fixture();
        let mut c = ctx(d.path(), TrustLevel::L3);
        c.write_approved = true;
        let patch_text = "--- a/a.rs\n+++ b/a.rs\n@@ -9,1 +9,1 @@\n-fn alpha() {}\n+fn alpha2() {}\n";
        let err = ToolRegistry::builtin()
            .call("apply_patch", &json!({"patch": patch_text}), &c)
            .await
            .unwrap_err();
        assert!(err.to_string().contains("漂移") || err.to_string().contains("冲突"), "{err}");
    }

    #[tokio::test]
    async fn search_finds_matches() {
        let d = fixture();
        let c = ctx(d.path(), TrustLevel::L1);
        let out = ToolRegistry::builtin()
            .call("search", &json!({"query": "beta"}), &c)
            .await
            .unwrap();
        assert!(out.content.contains("a.rs:2"));
    }

    #[tokio::test]
    async fn network_command_is_denied() {
        let d = fixture();
        let c = ctx(d.path(), TrustLevel::L4);
        let err = ToolRegistry::builtin()
            .call("run_command", &json!({"command": "curl https://x.test"}), &c)
            .await
            .unwrap_err();
        assert!(matches!(err, LoomError::PermissionDenied(_)));
    }

    #[test]
    fn adding_a_tool_is_one_registration() {
        struct Echo;
        #[async_trait]
        impl Tool for Echo {
            fn meta(&self) -> ToolMeta { ToolMeta::read_only("echo") }
            fn spec(&self) -> ToolSpec {
                ToolSpec { name: "echo".into(), description: "e".into(), parameters: json!({"type":"object"}) }
            }
            async fn call(&self, _a: &Value, _c: &ToolContext) -> LoomResult<ToolOutput> {
                Ok(ToolOutput::text("hi"))
            }
        }
        let mut r = ToolRegistry::default();
        r.register(Arc::new(Echo));
        assert_eq!(r.names(), vec!["echo".to_string()]);
    }

    #[test]
    fn subset_check_rejects_privilege_escalation() {
        let parent = vec!["read_file".to_string()];
        assert!(subset_ok(&parent, &["read_file".to_string()]));
        assert!(!subset_ok(&parent, &["write_file".to_string()]));
    }
}

#[cfg(test)]
mod external_tool_tests {
    use super::*;

    #[test]
    fn from_def_parses_valid_tool() {
        let def = json!({
            "name": "lint",
            "description": "Run linter",
            "command": ["cargo", "clippy"],
            "timeout_s": 60
        });
        let t = ExternalTool::from_def(&def).unwrap();
        assert_eq!(t.name, "lint");
        assert_eq!(t.description, "Run linter");
        assert_eq!(t.command, vec!["cargo", "clippy"]);
        assert_eq!(t.timeout_s, 60);
        assert_eq!(t.meta().side_effect, SideEffect::Exec);
    }

    #[test]
    fn from_def_rejects_missing_fields() {
        assert!(ExternalTool::from_def(&json!({"name": "x"})).is_none());
        assert!(ExternalTool::from_def(&json!({"name": "x", "command": []})).is_none());
        assert!(ExternalTool::from_def(&json!({"description": "x", "command": ["ls"]})).is_none());
    }

    #[test]
    fn from_def_defaults() {
        let def = json!({
            "name": "quick",
            "command": ["echo", "hello"]
        });
        let t = ExternalTool::from_def(&def).unwrap();
        assert_eq!(t.description, "");
        assert_eq!(t.timeout_s, 60);
        assert_eq!(t.output_cap, 8000);
    }

    #[test]
    fn build_registry_applies_whitelist() {
        let reg = build_registry(&["read_file".to_string()], &[]);
        let names = reg.names();
        assert!(names.contains(&"read_file".to_string()));
        assert!(!names.contains(&"write_file".to_string()));
        assert!(!names.contains(&"run_command".to_string()));
    }

    #[test]
    fn build_registry_empty_whitelist_keeps_all() {
        let reg = build_registry(&[], &[]);
        assert!(reg.names().len() >= 8); // all builtins
    }

    #[test]
    fn build_registry_adds_external() {
        let def = json!({
            "name": "my_lint",
            "description": "custom linter",
            "command": ["echo", "linted"]
        });
        let reg = build_registry(&[], &[def]);
        assert!(reg.names().contains(&"my_lint".to_string()));
        let spec = reg.get("my_lint").unwrap().spec();
        assert_eq!(spec.description, "custom linter");
    }

    #[tokio::test]
    async fn external_tool_executes_and_returns_output() {
        let d = tempfile::tempdir().unwrap();
        let trust = TrustPolicy { level: TrustLevel::L3, ..Default::default() };
        let txn = crate::txn::Transaction::begin(d.path(), "t").unwrap();
        let mut ctx = ToolContext::new(d.path(), trust, txn);
        // Pre-approve: the test is not interactive, so grant exec permission.
        ctx.command_approved = true;

        let def = json!({
            "name": "say",
            "description": "say something",
            "command": ["echo", "hello"],
            "timeout_s": 5
        });
        let tool = ExternalTool::from_def(&def).unwrap();
        let out = tool.call(&json!({"args": ["world"]}), &ctx).await.unwrap();
        assert!(out.content.contains("hello"));
        assert!(out.content.contains("world"));
    }

    #[tokio::test]
    async fn external_tool_respects_trust_gate() {
        let d = tempfile::tempdir().unwrap();
        // L0 = read-only: exec should be denied
        let trust = TrustPolicy { level: TrustLevel::L0, ..Default::default() };
        let txn = crate::txn::Transaction::begin(d.path(), "t").unwrap();
        let ctx = ToolContext::new(d.path(), trust, txn);

        let def = json!({
            "name": "say",
            "command": ["echo", "hi"]
        });
        let tool = ExternalTool::from_def(&def).unwrap();
        let result = tool.call(&json!({"args": []}), &ctx).await;
        assert!(result.is_err());
    }

    #[test]
    fn shell_quote_handles_special_chars() {
        let quoted = shell_quote(&["echo", "hello world", "it's"].into_iter().map(String::from).collect::<Vec<_>>());
        assert!(quoted.contains("'hello world'"));
        assert!(quoted.contains("'it'\\''s'"));
        assert!(quoted.starts_with("echo "));
    }
}
