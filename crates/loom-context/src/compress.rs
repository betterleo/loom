//! Layered compression (FR-17).
//!
//! Three conversation levels (turn / task / session) and four code tiers
//! (full / signatures / summary / path). The invariant that matters: after
//! compression the goal, the acceptance condition, the constraints, the failed
//! attempts and the open questions are still findable. Raw code is never kept
//! wholesale in a summary — it is replaced by signatures or a pointer.

use loom_core::message::{Message, Role};
use loom_core::util::{truncate_tokens, TokenEstimator};
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionLevel {
    /// One exchange: only the immediate result matters.
    Turn,
    /// A task: goal + constraints + progress.
    Task,
    /// A whole session: decisions + outcomes + open questions.
    Session,
}

impl CompressionLevel {
    pub fn as_str(self) -> &'static str {
        match self {
            CompressionLevel::Turn => "turn",
            CompressionLevel::Task => "task",
            CompressionLevel::Session => "session",
        }
    }

    /// How many recent messages stay verbatim.
    pub fn keep_recent(self) -> usize {
        match self {
            CompressionLevel::Turn => 6,
            CompressionLevel::Task => 10,
            CompressionLevel::Session => 4,
        }
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct CompactReport {
    pub level: String,
    pub messages_in: usize,
    pub messages_out: usize,
    pub before_tokens: u64,
    pub after_tokens: u64,
    pub dropped_code_blocks: usize,
    /// Sections that survived compression, in order.
    pub preserved: Vec<String>,
}

impl CompactReport {
    pub fn ratio(&self) -> f64 {
        if self.before_tokens == 0 {
            return 1.0;
        }
        self.after_tokens as f64 / self.before_tokens as f64
    }

    pub fn explain(&self) -> String {
        format!(
            "{} 级压缩：{} → {} 条消息，{} → {} tokens（保留 {:.0}%），省略代码块 {} 个，保留段落：{}",
            self.level,
            self.messages_in,
            self.messages_out,
            self.before_tokens,
            self.after_tokens,
            self.ratio() * 100.0,
            self.dropped_code_blocks,
            self.preserved.join("、")
        )
    }
}

pub fn compact_history(
    level: CompressionLevel,
    messages: &[Message],
    max_tokens: u64,
    est: &TokenEstimator,
) -> (Vec<Message>, CompactReport) {
    let before = est.estimate_messages(messages);
    let mut report = CompactReport {
        level: level.as_str().into(),
        messages_in: messages.len(),
        before_tokens: before,
        ..Default::default()
    };

    let keep = level.keep_recent();
    if messages.len() <= keep {
        report.messages_out = messages.len();
        report.after_tokens = before;
        return (messages.to_vec(), report);
    }

    let split = messages.len() - keep;
    let (older, recent) = messages.split_at(split);

    let mut sections: Vec<(String, String)> = Vec::new();

    // Count every code block in the older turns: the summary says how much code
    // was omitted instead of quietly shrinking the transcript.
    let dropped_code_blocks: usize = older.iter().map(|m| count_code_blocks(&m.content)).sum();
    report.dropped_code_blocks = dropped_code_blocks;

    // 1. Goal: the first real user message. Always first, always preserved.
    if let Some(goal) = older.iter().find(|m| m.role == Role::User) {
        let (text, _cut) = truncate_tokens(&strip_code(&goal.content), 220, est);
        sections.push(("目标".into(), text));
    }

    // 2. Acceptance condition: lines that look like a verification command.
    let mut acceptance: Vec<String> = Vec::new();
    for m in older.iter().filter(|m| m.role == Role::User) {
        for line in m.content.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let lower = l.to_ascii_lowercase();
            if lower.starts_with("验收")
                || lower.contains("验收命令")
                || lower.starts_with("acceptance")
                || l.contains("cargo test")
                || l.contains("npm test")
                || l.contains("pytest")
                || l.contains("go test")
            {
                acceptance.push(l.chars().take(160).collect());
            }
        }
    }
    if !acceptance.is_empty() {
        acceptance.dedup();
        acceptance.truncate(4);
        sections.push(("验收条件".into(), acceptance.join("\n")));
    }

    // 3. Constraints: explicit prohibitions and requirements.
    let mut constraints: Vec<String> = Vec::new();
    for m in older.iter().filter(|m| m.role == Role::User) {
        for line in m.content.lines() {
            let l = line.trim();
            if l.is_empty() || l.len() > 200 {
                continue;
            }
            let lower = l.to_ascii_lowercase();
            if ["必须", "不要", "禁止", "不得", "约束", "只能", "must", "never", "do not", "only"]
                .iter()
                .any(|k| lower.contains(k))
            {
                constraints.push(l.to_string());
            }
        }
    }
    if !constraints.is_empty() {
        constraints.dedup();
        constraints.truncate(8);
        sections.push(("约束".into(), constraints.join("\n")));
    }

    // 4. Failed attempts: the single most valuable thing to keep.
    let mut failures: Vec<String> = Vec::new();
    for m in older.iter() {
        if m.role != Role::Assistant && m.role != Role::Tool {
            continue;
        }
        let text = strip_code(&m.content);
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            let lower = l.to_ascii_lowercase();
            if ["失败", "错误", "报错", "超时", "拒绝", "error", "failed", "panic", "timeout", "denied"]
                .iter()
                .any(|k| lower.contains(k))
            {
                failures.push(format!("[{}] {}", m.role.as_str(), l.chars().take(180).collect::<String>()));
                break;
            }
        }
        if failures.len() >= 6 {
            break;
        }
    }
    if !failures.is_empty() {
        failures.dedup();
        sections.push(("已失败尝试".into(), failures.join("\n")));
    }

    // 5. Open questions.
    let mut open: Vec<String> = Vec::new();
    for m in older.iter().filter(|m| m.role == Role::Assistant) {
        let text = strip_code(&m.content);
        for line in text.lines() {
            let l = line.trim();
            if l.is_empty() {
                continue;
            }
            if l.contains('？') || l.contains('?') || l.contains("待确认") || l.contains("需要确认") {
                open.push(l.chars().take(160).collect());
                break;
            }
        }
        if open.len() >= 5 {
            break;
        }
    }
    if !open.is_empty() {
        open.dedup();
        sections.push(("未决问题".into(), open.join("\n")));
    }

    // 6. Progress: the last few assistant conclusions, one line each.
    let mut progress: Vec<String> = Vec::new();
    for m in older.iter().filter(|m| m.role == Role::Assistant).rev().take(4) {
        let text = strip_code(&m.content);
        if let Some(first) = text.lines().map(str::trim).find(|l| !l.is_empty()) {
            progress.push(first.chars().take(140).collect());
        }
    }
    progress.reverse();
    if !progress.is_empty() {
        sections.push(("进展".into(), progress.join("\n")));
    }

    if dropped_code_blocks > 0 {
        sections.push((
            "已省略代码".into(),
            format!("[代码块已省略] 共 {dropped_code_blocks} 个代码块未保留，需要时按路径重新读取。"),
        ));
    }

    // Render, then trim the tail (progress) if over budget. The first four
    // sections are the ones the requirement names, so they are never cut.
    let mut body = String::from("# 历史摘要（较早轮次已压缩）\n");
    for (title, content) in &sections {
        body.push_str(&format!("\n## {title}\n{content}\n"));
    }
    if est.estimate(&body) > max_tokens {
        let protected: String = sections
            .iter()
            .take(4)
            .map(|(t, c)| format!("\n## {t}\n{c}\n"))
            .collect();
        let (kept, _) = truncate_tokens(&protected, max_tokens, est);
        body = format!("# 历史摘要（较早轮次已压缩）\n{kept}\n");
        report.preserved = sections.iter().take(4).map(|(t, _)| t.clone()).collect();
    } else {
        report.preserved = sections.iter().map(|(t, _)| t.clone()).collect();
    }

    let mut out = Vec::with_capacity(keep + 1);
    out.push(Message::system(body));
    for m in recent {
        // Thinking traces are never worth their tokens after the fact.
        let mut m = m.clone();
        m.thinking = None;
        out.push(m);
    }

    report.messages_out = out.len();
    report.after_tokens = est.estimate_messages(&out);
    (out, report)
}

/// Remove fenced code blocks and inline triple-backtick noise. Counted so the
/// report can say how much code was omitted rather than pretending it vanished.
pub fn strip_code(text: &str) -> String {
    let mut out = String::new();
    let mut in_fence = false;
    for line in text.lines() {
        if line.trim_start().starts_with("```") {
            if !in_fence {
                out.push_str("[代码块已省略]\n");
            }
            in_fence = !in_fence;
            continue;
        }
        if !in_fence {
            out.push_str(line);
            out.push('\n');
        }
    }
    out.trim().to_string()
}

pub fn count_code_blocks(text: &str) -> usize {
    text.lines().filter(|l| l.trim_start().starts_with("```")).count() / 2
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CompressionTier {
    Full,
    Signatures,
    Summary,
    Path,
}

/// Code compression. `Signatures` keeps imports and definition lines only;
/// `Summary` uses the index's file summary; `Path` is a pure pointer.
pub fn compress_code(
    path: &str,
    content: &str,
    tier: CompressionTier,
    summary: Option<&str>,
) -> String {
    match tier {
        CompressionTier::Full => content.to_string(),
        CompressionTier::Path => format!("// {path}（内容已省略）"),
        CompressionTier::Summary => format!(
            "// {path}\n// {}\n// [文件摘要]",
            summary.unwrap_or("无摘要")
        ),
        CompressionTier::Signatures => {
            let mut kept: Vec<String> = Vec::new();
            let mut header_lines = 0;
            for line in content.lines() {
                let t = line.trim();
                if t.is_empty() {
                    continue;
                }
                let is_header = header_lines < 5
                    && (t.starts_with("//") || t.starts_with('#') || t.starts_with("/*") || t.starts_with('*'));
                if is_header {
                    kept.push(line.to_string());
                    header_lines += 1;
                    continue;
                }
                if is_definition_line(t) {
                    kept.push(line.to_string());
                }
            }
            if kept.is_empty() {
                return format!("// {path}（无签名可提取）");
            }
            format!("// {path}\n// [仅保留签名]\n{}", kept.join("\n"))
        }
    }
}

fn is_definition_line(t: &str) -> bool {
    let s = t.trim_start_matches("pub ").trim_start_matches("export ").trim_start_matches("public ");
    if s.starts_with("use ")
        || s.starts_with("import ")
        || s.starts_with("from ")
        || s.starts_with("#include")
        || s.starts_with("package ")
        || s.starts_with("mod ")
        || s.starts_with("#[")
    {
        return true;
    }
    const KEYS: &[&str] = &[
        "fn ", "def ", "class ", "struct ", "enum ", "trait ", "impl ", "interface ", "type ",
        "const ", "static ", "func ", "namespace ", "module ", "async fn ", "unsafe fn ",
    ];
    KEYS.iter().any(|k| s.starts_with(k) || s.contains(&format!(" {k}")))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn est() -> TokenEstimator {
        TokenEstimator::default()
    }

    fn convo() -> Vec<Message> {
        let mut v = vec![
            Message::user("目标：修复登录超时。验收命令：cargo test auth。"),
            Message::user("约束：不要修改数据库 schema，必须保持 API 兼容。"),
        ];
        for i in 0..6 {
            v.push(Message::assistant(format!("步骤 {i} 完成。\n```rust\nfn x() {{}}\n```")));
            v.push(Message::tool_result(format!("c{i}"), "run", format!("error: 编译失败 第 {i} 次")));
        }
        v.push(Message::assistant("还需要确认：是否允许升级依赖版本？"));
        v.push(Message::user("继续"));
        v
    }

    #[test]
    fn summary_keeps_goal_constraints_and_failures() {
        let msgs = convo();
        let (out, report) = compact_history(CompressionLevel::Session, &msgs, 4000, &est());
        let joined: String = out.iter().map(|m| m.content.clone()).collect();
        assert!(joined.contains("修复登录超时"), "{joined}");
        assert!(joined.contains("cargo test auth"));
        assert!(joined.contains("不要修改数据库 schema"));
        assert!(joined.contains("编译失败"));
        assert!(report.preserved.contains(&"目标".to_string()));
        assert!(report.preserved.contains(&"已失败尝试".to_string()));
        assert!(report.dropped_code_blocks > 0);
    }

    #[test]
    fn raw_code_is_not_kept_in_summary() {
        let msgs = convo();
        let (out, _) = compact_history(CompressionLevel::Session, &msgs, 4000, &est());
        let summary = &out[0].content;
        assert!(!summary.contains("fn x()"), "code must not survive verbatim: {summary}");
        assert!(summary.contains("[代码块已省略]"));
    }

    #[test]
    fn short_conversation_is_untouched() {
        let msgs = vec![Message::user("hi"), Message::assistant("ok")];
        let (out, report) = compact_history(CompressionLevel::Task, &msgs, 4000, &est());
        assert_eq!(out.len(), 2);
        assert_eq!(report.before_tokens, report.after_tokens);
    }

    #[test]
    fn thinking_is_dropped_from_recent() {
        let mut msgs = convo();
        msgs.last_mut().unwrap().thinking = Some("很长很长的思考".into());
        let (out, _) = compact_history(CompressionLevel::Turn, &msgs, 8000, &est());
        assert!(out.iter().all(|m| m.thinking.is_none()));
    }

    #[test]
    fn signature_tier_keeps_only_definitions() {
        let code = "// header\nuse std::io;\npub fn alpha() {\n    let x = 1;\n}\nstruct B;\n";
        let out = compress_code("a.rs", code, CompressionTier::Signatures, None);
        assert!(out.contains("fn alpha"));
        assert!(out.contains("use std::io"));
        assert!(!out.contains("let x = 1"));
        assert!(out.contains("仅保留签名"));
    }

    #[test]
    fn path_tier_is_a_pointer() {
        let out = compress_code("a.rs", "secret", CompressionTier::Path, None);
        assert!(out.contains("a.rs"));
        assert!(!out.contains("secret"));
    }

    #[test]
    fn strip_code_removes_fences() {
        let t = "before\n```py\nprint(1)\n```\nafter";
        let s = strip_code(t);
        assert!(s.contains("before"));
        assert!(s.contains("after"));
        assert!(!s.contains("print(1)"));
        assert_eq!(count_code_blocks(t), 1);
    }
}
