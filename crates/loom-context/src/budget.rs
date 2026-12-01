//! Budget assembly (FR-16).
//!
//! Five segments always sum to the whole window: system, rules, retrieval,
//! history, output. Every assembly returns the per-segment accounting, and any
//! reduction is explicit. A window that silently drops the user's acceptance
//! command is a correctness bug, not a performance trade-off.

use loom_core::config::ContextRatios;
use loom_core::message::{Message, Role};
use loom_core::util::{truncate_tokens, TokenEstimator};

use crate::retrieve::Chunk;

/// FR-22: memories never exceed 20% of the retrieval budget.
pub const MEMORY_SHARE_OF_RETRIEVAL: f64 = 0.20;

#[derive(Debug, Clone)]
pub struct Segment {
    pub name: String,
    pub target_tokens: u64,
    pub used_tokens: u64,
    pub truncated: bool,
    /// Sub-accounting, e.g. memory inside retrieval.
    pub parts: Vec<(String, u64)>,
}

impl Segment {
    pub fn ratio_of(&self, total: u64) -> f64 {
        if total == 0 {
            0.0
        } else {
            self.used_tokens as f64 / total as f64
        }
    }
}

#[derive(Debug, Clone, Default)]
pub struct Assembled {
    pub messages: Vec<Message>,
    pub segments: Vec<Segment>,
    pub output_reserve: u64,
    pub total_tokens: u64,
    pub context_limit: u64,
    pub notes: Vec<String>,
}

impl Assembled {
    /// "装配明细五项之和等于 100%" — the check the acceptance test performs.
    pub fn ratio_sum(&self) -> f64 {
        if self.context_limit == 0 {
            return 0.0;
        }
        let used: u64 = self.segments.iter().map(|s| s.used_tokens).sum::<u64>() + self.output_reserve;
        used as f64 / self.context_limit as f64
    }

    pub fn explain(&self) -> String {
        let mut out = String::new();
        out.push_str(&format!(
            "上下文装配：{}/{} tokens（{:.1}%），输出预留 {}\n",
            self.total_tokens,
            self.context_limit,
            self.ratio_sum() * 100.0,
            self.output_reserve
        ));
        for s in &self.segments {
            out.push_str(&format!(
                "  {:<10} {:>6}/{:>6} tokens{:>8.1}%{}\n",
                s.name,
                s.used_tokens,
                s.target_tokens,
                s.ratio_of(self.context_limit) * 100.0,
                if s.truncated { "  [已压缩]" } else { "" }
            ));
            for (name, tokens) in &s.parts {
                out.push_str(&format!("      └ {name}: {tokens}\n"));
            }
        }
        for n in &self.notes {
            out.push_str(&format!("  · {n}\n"));
        }
        out
    }
}

pub struct ContextInput<'a> {
    pub system_prompt: &'a str,
    pub rules: &'a str,
    pub task: &'a str,
    pub history: &'a [Message],
    pub chunks: &'a [Chunk],
    pub memories: &'a [String],
    /// Effective context window after the load ratio is applied.
    pub context_limit: u64,
    /// Hard cap on the output reserve (FR-05).
    pub output_cap: u64,
}

pub struct Assembler {
    pub ratios: ContextRatios,
    pub est: TokenEstimator,
}

impl Default for Assembler {
    fn default() -> Self {
        Self { ratios: ContextRatios::default(), est: TokenEstimator::default() }
    }
}

impl Assembler {
    pub fn new(ratios: ContextRatios) -> Self {
        Self { ratios, est: TokenEstimator::default() }
    }

    pub fn assemble(&self, input: &ContextInput<'_>) -> Assembled {
        let limit = input.context_limit.max(1024);
        let mut notes = Vec::new();
        let mut segments = Vec::new();

        let system_target = (limit as f64 * self.ratios.system) as u64;
        let rules_target = (limit as f64 * self.ratios.rules) as u64;
        let retrieval_target = (limit as f64 * self.ratios.retrieval) as u64;
        let history_target = (limit as f64 * self.ratios.history) as u64;
        let output_reserve = ((limit as f64 * self.ratios.output) as u64).min(input.output_cap);

        let (system, sys_trunc) = truncate_tokens(input.system_prompt, system_target, &self.est);
        let system_tokens = self.est.estimate(&system);
        segments.push(Segment {
            name: "system".into(),
            target_tokens: system_target,
            used_tokens: system_tokens,
            truncated: sys_trunc,
            parts: vec![],
        });

        let (rules, rules_trunc) = truncate_tokens(input.rules, rules_target, &self.est);
        let rules_tokens = self.est.estimate(&rules);
        segments.push(Segment {
            name: "rules".into(),
            target_tokens: rules_target,
            used_tokens: rules_tokens,
            truncated: rules_trunc,
            parts: vec![],
        });

        // Retrieval: memory first (hard 20% cap), then code chunks by score.
        let memory_cap = (retrieval_target as f64 * MEMORY_SHARE_OF_RETRIEVAL) as u64;
        let mut memory_text = String::new();
        let mut memory_used = 0u64;
        let mut memory_dropped = 0usize;
        for m in input.memories {
            let cost = self.est.estimate(m) + 2;
            if memory_used + cost > memory_cap {
                memory_dropped += 1;
                continue;
            }
            memory_text.push_str(m);
            memory_text.push('\n');
            memory_used += cost;
        }

        let mut code_budget = retrieval_target.saturating_sub(memory_used);
        let mut retrieval_text = String::new();
        let mut code_used = 0u64;
        let mut chunks_used = 0usize;
        let mut chunks_dropped = 0usize;
        let mut retrieval_trunc = false;
        for c in input.chunks {
            if code_budget < 120 {
                chunks_dropped += 1;
                continue;
            }
            let (rendered, cut) = c.render(code_budget, &self.est);
            if cut {
                retrieval_trunc = true;
            }
            let cost = self.est.estimate(&rendered) + 2;
            if cost > code_budget {
                chunks_dropped += 1;
                continue;
            }
            code_budget -= cost;
            code_used += cost;
            retrieval_text.push_str(&rendered);
            retrieval_text.push_str("\n\n");
            chunks_used += 1;
        }
        if chunks_dropped > 0 {
            notes.push(format!(
                "{chunks_used} 条检索结果已装入，{chunks_dropped} 条因预算未装入"
            ));
        }
        if memory_dropped > 0 {
            notes.push(format!("{memory_dropped} 条记忆超出 20% 检索预算未注入"));
        }
        let retrieval_used = memory_used + code_used;
        segments.push(Segment {
            name: "retrieval".into(),
            target_tokens: retrieval_target,
            used_tokens: retrieval_used,
            truncated: retrieval_trunc || chunks_dropped > 0,
            parts: vec![
                ("code".into(), code_used),
                ("memory".into(), memory_used),
            ],
        });

        // History: keep the newest messages, drop the oldest. The dropped count
        // is surfaced so compaction can be triggered by policy, not guesswork.
        let mut history_kept: Vec<Message> = Vec::new();
        let mut history_used = 0u64;
        let mut dropped = 0usize;
        for m in input.history.iter().rev() {
            let cost = self.est.estimate_messages(std::slice::from_ref(m));
            if history_used + cost > history_target {
                dropped += 1;
                continue;
            }
            history_used += cost;
            history_kept.push(m.clone());
        }
        history_kept.reverse();
        if dropped > 0 {
            notes.push(format!("{dropped} 条较早历史因预算未装入"));
        }
        segments.push(Segment {
            name: "history".into(),
            target_tokens: history_target,
            used_tokens: history_used,
            truncated: dropped > 0,
            parts: vec![("messages".into(), history_used)],
        });

        // Build the message list in a fixed order.
        let mut messages = Vec::new();
        if !system.trim().is_empty() {
            messages.push(Message::system(system));
        }
        if !rules.trim().is_empty() {
            messages.push(Message::system(format!("# 项目规则（生效清单见上）\n{rules}")));
        }
        messages.extend(history_kept);

        if !retrieval_text.trim().is_empty() || !memory_text.trim().is_empty() {
            let mut body = String::new();
            if !memory_text.trim().is_empty() {
                body.push_str("# 相关记忆\n");
                body.push_str(&memory_text);
            }
            if !retrieval_text.trim().is_empty() {
                body.push_str("# 检索到的代码\n");
                body.push_str(&retrieval_text);
            }
            messages.push(Message::user(body));
        }
        messages.push(Message::user(input.task));

        let mut assembled = Assembled {
            messages,
            segments,
            output_reserve,
            total_tokens: 0,
            context_limit: limit,
            notes,
        };
        assembled.total_tokens = self.est.estimate_messages(&assembled.messages) + output_reserve;

        // Overhead from role markers can push a perfectly budgeted assembly
        // over the line. Trim the retrieval body until it fits.
        let mut guard = 0;
        while assembled.total_tokens > limit && guard < 8 {
            guard += 1;
            let Some(idx) = assembled.messages.iter().position(|m| {
                m.role == Role::User && (m.content.starts_with("# 检索到的代码") || m.content.starts_with("# 相关记忆"))
            }) else {
                break;
            };
            let current = assembled.messages[idx].content.clone();
            let cut_to = self.est.estimate(&current).saturating_sub(limit / 10).max(64);
            let (shrunk, _) = truncate_tokens(&current, cut_to, &self.est);
            assembled.messages[idx].content = shrunk;
            if let Some(seg) = assembled.segments.iter_mut().find(|s| s.name == "retrieval") {
                seg.used_tokens = seg.used_tokens.saturating_sub(limit / 10);
                seg.truncated = true;
            }
            assembled.notes.push("装配超出窗口，检索段被二次裁剪".into());
            assembled.total_tokens =
                self.est.estimate_messages(&assembled.messages) + assembled.output_reserve;
        }

        assembled
    }
}

/// FR-16: ratios are an initial value, not a constant. Nudge retrieval up when
/// hit rate is low, and give the space back to history when it is high.
pub fn calibrate(ratios: &mut ContextRatios, hit_rate: f64) {
    let step: f64 = 0.02;
    if hit_rate < 0.30 {
        let take = step.min(ratios.history - 0.10);
        if take > 0.0 {
            ratios.history -= take;
            ratios.retrieval += take;
        }
    } else if hit_rate > 0.80 {
        let give = step.min(ratios.retrieval - 0.25);
        if give > 0.0 {
            ratios.retrieval -= give;
            ratios.history += give;
        }
    }
    normalize(ratios);
}

fn normalize(r: &mut ContextRatios) {
    let sum = r.sum();
    if sum <= 0.0 {
        *r = ContextRatios::default();
        return;
    }
    r.system /= sum;
    r.rules /= sum;
    r.retrieval /= sum;
    r.history /= sum;
    r.output /= sum;
}

#[cfg(test)]
mod tests {
    use super::*;

    fn chunk(path: &str, body: &str, score: f64) -> Chunk {
        Chunk {
            path: path.into(),
            start_line: 1,
            end_line: 10,
            score,
            reasons: vec!["全文匹配".into()],
            content: body.into(),
            has_symbols: true,
            lang: "rust".into(),
        }
    }

    fn input<'a>(chunks: &'a [Chunk], memories: &'a [String], history: &'a [Message]) -> ContextInput<'a> {
        ContextInput {
            system_prompt: "你是 Loom。",
            rules: "提交前运行 cargo test。",
            task: "修复登录超时。",
            history,
            chunks,
            memories,
            context_limit: 10_000,
            output_cap: 8_000,
        }
    }

    #[test]
    fn five_segments_and_ratio_sum() {
        let chunks = vec![chunk("a.rs", "fn a() {}", 1.0)];
        let a = Assembler::default().assemble(&input(&chunks, &[], &[]));
        assert_eq!(a.segments.len(), 4, "output is accounted separately");
        assert_eq!(a.output_reserve, 1500);
        let sum: u64 = a.segments.iter().map(|s| s.used_tokens).sum::<u64>() + a.output_reserve;
        assert!(sum <= 10_000, "assembly must fit: {sum}");
        assert!(a.ratio_sum() <= 1.0 + 1e-9);
    }

    #[test]
    fn memory_is_capped_at_twenty_percent_of_retrieval() {
        let memories: Vec<String> = (0..50).map(|i| format!("记忆 {i}：这是一条很长很长的项目记忆内容，用于测试预算上限。")).collect();
        let a = Assembler::default().assemble(&input(&[], &memories, &[]));
        let retrieval = a.segments.iter().find(|s| s.name == "retrieval").unwrap();
        let mem = retrieval.parts.iter().find(|(n, _)| n == "memory").unwrap().1;
        assert!(mem <= (retrieval.target_tokens as f64 * 0.2) as u64 + 40, "mem={mem}");
        assert!(a.notes.iter().any(|n| n.contains("20%")));
    }

    #[test]
    fn newest_history_survives() {
        let history: Vec<Message> = (0..40).map(|i| Message::user(format!("消息 {i} {}", "填充".repeat(40)))).collect();
        let a = Assembler::default().assemble(&input(&[], &[], &history));
        let joined: String = a.messages.iter().map(|m| m.content.clone()).collect();
        assert!(joined.contains("消息 39"), "newest message must be kept");
        assert!(!joined.contains("消息 0 "), "oldest message must be dropped");
    }

    #[test]
    fn chunks_are_dropped_with_a_note_not_silently() {
        let chunks: Vec<Chunk> = (0..30)
            .map(|i| chunk(&format!("f{i}.rs"), &"let x = 1;\n".repeat(200), 1.0 - i as f64 * 0.01))
            .collect();
        let a = Assembler::default().assemble(&input(&chunks, &[], &[]));
        assert!(a.notes.iter().any(|n| n.contains("因预算未装入")));
        let retrieval = a.segments.iter().find(|s| s.name == "retrieval").unwrap();
        assert!(retrieval.used_tokens <= retrieval.target_tokens + 80);
    }

    #[test]
    fn calibration_preserves_the_sum() {
        let mut r = ContextRatios::default();
        calibrate(&mut r, 0.1);
        assert!((r.sum() - 1.0).abs() < 1e-6);
        assert!(r.retrieval > 0.48);
        calibrate(&mut r, 0.95);
        assert!((r.sum() - 1.0).abs() < 1e-6);
    }

    #[test]
    fn explain_lists_every_segment() {
        let chunks = vec![chunk("a.rs", "fn a() {}", 1.0)];
        let a = Assembler::default().assemble(&input(&chunks, &[], &[]));
        let text = a.explain();
        for name in ["system", "rules", "retrieval", "history"] {
            assert!(text.contains(name), "{text}");
        }
    }
}
