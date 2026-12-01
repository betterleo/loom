//! Verification loop (FR-27).
//!
//! The hard rule is the stop condition: at most three repair rounds. When the
//! third round still fails, Loom stops and prints a diagnosis. It never keeps
//! editing in the hope that the fourth attempt works — local models tend to
//! reinforce their own mistakes.

use std::path::Path;

use loom_core::trust::{TrustPolicy};
use loom_core::LoomError;
use serde::{Deserialize, Serialize};
use tokio_util::sync::CancellationToken;

use crate::sandbox::{self, CommandPolicy, ExecOutcome};

pub const MAX_ROUNDS: u32 = 3;

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct CommandResult {
    pub command: String,
    pub exit_code: Option<i32>,
    pub passed: bool,
    pub timed_out: bool,
    pub duration_ms: u128,
    pub output: String,
    pub output_truncated: bool,
    /// Set when the policy refused the command instead of running it.
    pub denied_reason: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct RoundResult {
    pub round: u32,
    pub results: Vec<CommandResult>,
    pub passed: bool,
}

impl RoundResult {
    pub fn failed_commands(&self) -> Vec<&CommandResult> {
        self.results.iter().filter(|r| !r.passed).collect()
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct Diagnosis {
    pub failed_commands: Vec<String>,
    pub error_lines: Vec<String>,
    pub summary: String,
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct VerifyReport {
    pub passed: bool,
    pub rounds: Vec<RoundResult>,
    pub diagnosis: Option<Diagnosis>,
    pub stopped_reason: Option<String>,
}

impl VerifyReport {
    pub fn rounds_used(&self) -> u32 {
        self.rounds.len() as u32
    }

    pub fn explain(&self) -> String {
        let mut out = String::new();
        out.push_str(if self.passed { "验证通过" } else { "验证未通过" });
        out.push_str(&format!("（{} 轮）\n", self.rounds.len()));
        for r in &self.rounds {
            out.push_str(&format!(
                "  第 {} 轮：{}，{} 条命令\n",
                r.round,
                if r.passed { "通过" } else { "失败" },
                r.results.len()
            ));
        }
        if let Some(d) = &self.diagnosis {
            out.push_str(&format!("\n{}\n", d.summary));
            for line in &d.error_lines {
                out.push_str(&format!("  · {line}\n"));
            }
        }
        out
    }
}

pub struct Verifier {
    pub commands: Vec<String>,
    pub max_rounds: u32,
    pub timeout_s: u64,
    pub output_cap_tokens: u64,
    pub policy: CommandPolicy,
    pub trust: TrustPolicy,
    /// Tests and pre-approved plans may bypass the three-state command gate.
    pub enforce_policy: bool,
    /// Set for commands that came from a confirmed plan: trust-Ask is skipped,
    /// but network/destructive commands are still refused.
    pub plan_trusted: bool,
}

impl Verifier {
    pub fn new(commands: Vec<String>, trust: TrustPolicy) -> Self {
        Self {
            commands,
            max_rounds: MAX_ROUNDS,
            timeout_s: 120,
            output_cap_tokens: 8000,
            policy: CommandPolicy::default(),
            trust,
            enforce_policy: true,
            plan_trusted: false,
        }
    }

    /// Run all commands once. Stops at the first failure: later commands often
    /// depend on the earlier ones, and running them anyway produces noise.
    pub async fn run_round(
        &self,
        cwd: &Path,
        round: u32,
        cancel: CancellationToken,
    ) -> RoundResult {
        let mut results = Vec::new();
        let mut passed = true;

        for cmd in &self.commands {
            if cancel.is_cancelled() {
                results.push(CommandResult {
                    command: cmd.clone(),
                    exit_code: None,
                    passed: false,
                    timed_out: false,
                    duration_ms: 0,
                    output: String::new(),
                    output_truncated: false,
                    denied_reason: Some("已取消".into()),
                });
                passed = false;
                break;
            }

            let outcome = if self.plan_trusted {
                sandbox::run_for_plan(
                    &self.policy,
                    cwd,
                    cmd,
                    self.timeout_s,
                    self.output_cap_tokens,
                    cancel.clone(),
                )
                .await
            } else if self.enforce_policy {
                sandbox::run_command(
                    &self.policy,
                    &self.trust,
                    cwd,
                    cmd,
                    self.timeout_s,
                    self.output_cap_tokens,
                    cancel.clone(),
                )
                .await
            } else {
                sandbox::execute(cwd, cmd, self.timeout_s, self.output_cap_tokens, cancel.clone()).await
            };

            match outcome {
                Ok(o) => {
                    let ok = o.success();
                    if !ok {
                        passed = false;
                    }
                    results.push(to_result(cmd, o, None));
                    if !ok {
                        break;
                    }
                }
                Err(LoomError::PermissionDenied(reason)) => {
                    passed = false;
                    results.push(CommandResult {
                        command: cmd.clone(),
                        exit_code: None,
                        passed: false,
                        timed_out: false,
                        duration_ms: 0,
                        output: String::new(),
                        output_truncated: false,
                        denied_reason: Some(reason),
                    });
                    break;
                }
                Err(e) => {
                    passed = false;
                    results.push(CommandResult {
                        command: cmd.clone(),
                        exit_code: None,
                        passed: false,
                        timed_out: false,
                        duration_ms: 0,
                        output: e.to_string(),
                        output_truncated: false,
                        denied_reason: None,
                    });
                    break;
                }
            }
        }

        RoundResult { round, results, passed }
    }

    /// Retry without repair until the rounds are exhausted. The runner uses its
    /// own loop when a model can actually fix the failure; this method exists
    /// for the "no repair possible" path and for the acceptance test that
    /// proves the loop stops at three.
    pub async fn run_until_exhausted(
        &self,
        cwd: &Path,
        cancel: CancellationToken,
    ) -> VerifyReport {
        let mut rounds = Vec::new();
        for round in 1..=self.max_rounds {
            let r = self.run_round(cwd, round, cancel.clone()).await;
            let passed = r.passed;
            rounds.push(r);
            if passed {
                return VerifyReport { passed: true, rounds, diagnosis: None, stopped_reason: None };
            }
            if cancel.is_cancelled() {
                return VerifyReport {
                    passed: false,
                    diagnosis: Some(diagnose(&rounds)),
                    stopped_reason: Some("已取消".into()),
                    rounds,
                };
            }
        }
        let diagnosis = diagnose(&rounds);
        VerifyReport {
            passed: false,
            rounds,
            diagnosis: Some(diagnosis),
            stopped_reason: Some(format!("{MAX_ROUNDS} 轮修复后仍未通过，已停止并输出诊断")),
        }
    }
}

fn to_result(cmd: &str, o: ExecOutcome, denied: Option<String>) -> CommandResult {
    CommandResult {
        command: cmd.to_string(),
        exit_code: o.exit_code,
        passed: o.success(),
        timed_out: o.timed_out,
        duration_ms: o.duration_ms,
        output: o.combined(),
        output_truncated: o.truncated,
        denied_reason: denied,
    }
}

fn diagnose(rounds: &[RoundResult]) -> Diagnosis {
    let last = rounds.last();
    let mut failed_commands = Vec::new();
    let mut error_lines: Vec<String> = Vec::new();

    if let Some(r) = last {
        for c in r.failed_commands() {
            failed_commands.push(c.command.clone());
            if let Some(reason) = &c.denied_reason {
                error_lines.push(format!("{}：{reason}", c.command));
                continue;
            }
            if c.timed_out {
                error_lines.push(format!("{}：超时", c.command));
            }
            for line in c.output.lines() {
                let l = line.trim();
                if l.is_empty() {
                    continue;
                }
                let lower = l.to_ascii_lowercase();
                if lower.starts_with("error")
                    || lower.contains("error[")
                    || lower.contains("panicked")
                    || lower.contains("failed")
                    || lower.contains("失败")
                    || lower.contains("assertion")
                {
                    error_lines.push(l.chars().take(200).collect());
                    if error_lines.len() >= 10 {
                        break;
                    }
                }
            }
        }
    }

    let summary = if failed_commands.is_empty() {
        "验证未通过，但没有可定位的错误行".to_string()
    } else {
        format!(
            "诊断：{} 条命令失败（{}），已用完 {} 轮修复预算。请人工检查上述错误后重新运行，禁止继续盲改。",
            failed_commands.len(),
            failed_commands.join("、"),
            rounds.len()
        )
    };

    Diagnosis { failed_commands, error_lines, summary }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn verifier(cmds: &[&str]) -> Verifier {
        let mut v = Verifier::new(cmds.iter().map(|s| s.to_string()).collect(), TrustPolicy::default());
        v.enforce_policy = false;
        v
    }

    #[tokio::test]
    async fn passing_commands_stop_after_one_round() {
        let dir = tempfile::tempdir().unwrap();
        let v = verifier(&["true"]);
        let report = v.run_until_exhausted(dir.path(), CancellationToken::new()).await;
        assert!(report.passed);
        assert_eq!(report.rounds.len(), 1);
    }

    #[tokio::test]
    async fn failure_stops_after_exactly_three_rounds_with_diagnosis() {
        let dir = tempfile::tempdir().unwrap();
        let v = verifier(&["echo 'error[E0425]: cannot find value' >&2; false"]);
        let report = v.run_until_exhausted(dir.path(), CancellationToken::new()).await;
        assert!(!report.passed);
        assert_eq!(report.rounds.len(), 3);
        let d = report.diagnosis.unwrap();
        assert!(d.summary.contains("3 轮"));
        assert!(d.error_lines.iter().any(|l| l.contains("E0425")), "{:?}", d.error_lines);
    }

    #[tokio::test]
    async fn later_commands_are_not_run_after_a_failure() {
        let dir = tempfile::tempdir().unwrap();
        let v = verifier(&["false", "echo should-not-run"]);
        let r = v.run_round(dir.path(), 1, CancellationToken::new()).await;
        assert!(!r.passed);
        assert_eq!(r.results.len(), 1);
    }

    #[tokio::test]
    async fn timeout_is_a_failure_not_a_hang() {
        let dir = tempfile::tempdir().unwrap();
        let mut v = verifier(&["sleep 5"]);
        v.timeout_s = 1;
        let r = v.run_round(dir.path(), 1, CancellationToken::new()).await;
        assert!(!r.passed);
        assert!(r.results[0].timed_out);
    }
}
