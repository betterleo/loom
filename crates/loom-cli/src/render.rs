//! Output helpers. All human output goes through here so `--json` and `--quiet`
//! stay consistent, and prompts always go to stderr (stdout remains pipeable).

use std::io::{IsTerminal, Write};

use loom_core::plan::{Plan, PlanStep};

pub fn heading(s: &str) {
    println!("{s}");
}

pub fn kv(key: &str, value: impl std::fmt::Display) {
    println!("  {key:<12} {value}");
}

pub fn warn(s: &str) {
    eprintln!("警告：{s}");
}

pub fn note(s: &str) {
    eprintln!("{s}");
}

/// Ask a yes/no question on stderr. Non-interactive stdin means "no": a gate
/// that defaults to yes is not a gate.
pub fn confirm(question: &str) -> bool {
    if !std::io::stdin().is_terminal() {
        eprintln!("{question}\n  非交互输入，视为拒绝。");
        return false;
    }
    eprint!("{question}\n确认？[y/N] ");
    let _ = std::io::stderr().flush();
    let mut line = String::new();
    if std::io::stdin().read_line(&mut line).is_err() {
        return false;
    }
    matches!(line.trim().to_ascii_lowercase().as_str(), "y" | "yes" | "是")
}

pub fn short(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

pub fn cu(value: f64) -> String {
    format!("{value:.2} CU")
}

pub fn print_plan(plan: &Plan) {
    println!("计划 {}  {}", plan.id, if plan.confirmed { "（已确认）" } else { "（未确认）" });
    println!("任务：{}", plan.task);
    println!("共 {} 步，预估 {}", plan.steps.len(), cu(plan.estimated_cu.max(0.0)));
    for (i, step) in plan.steps.iter().enumerate() {
        print_step(i + 1, step);
    }
}

pub fn print_step(index: usize, step: &PlanStep) {
    println!(
        "  {index}. [{}] {}",
        if step.writes { "写" } else { "读" },
        step.goal
    );
    if !step.files.is_empty() {
        println!("     文件：{}", step.files.join(", "));
    }
    if !step.verify.is_empty() {
        println!("     验收：{}", step.verify.join(" && "));
    }
    if step.estimated_cu > 0.0 {
        println!("     预估：{}", cu(step.estimated_cu));
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn short_respects_char_boundaries() {
        assert_eq!(short("你好世界", 2), "你好…");
        assert_eq!(short("ab", 5), "ab");
    }

    #[test]
    fn cu_is_two_decimals() {
        assert_eq!(cu(1.234), "1.23 CU");
    }
}
