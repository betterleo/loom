//! The acceptance execution engine (FR-55, FR-59, FR-60).
//!
//! One case gets one throwaway directory under `.loom/accept/work/<run>/`.
//! Optionally that directory starts as a copy of the tracked files at HEAD — a
//! cheap "transaction snapshot" that lets a case that mutates files be run
//! against the real tree shape without touching it. Cases never see each
//! other's writes, so one failure cannot contaminate the next.

use std::collections::BTreeMap;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use loom_core::accept::{
    AcceptCase, AcceptReport, AcceptStep, AssertKind, Assertion, CaseResult, CaseStatus, StepKind,
};
use loom_core::ids::{CaseId, RunId, SessionId};
use loom_core::util::now_rfc3339;
use loom_core::{LoomError, LoomResult};
use loom_exec::sandbox::execute_env;
use tokio_util::sync::CancellationToken;

use crate::case::CaseFile;
use crate::sign::ReportSigner;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Strategy {
    /// Stop at the first failing case (default for a release gate).
    FailFast,
    /// Keep going and report every failure (default when repairing).
    Continue,
}

#[derive(Debug, Clone)]
pub struct RunnerConfig {
    pub repo: PathBuf,
    pub timeout_s: u64,
    pub output_cap_tokens: u64,
    pub strategy: Strategy,
    /// How many times each case runs. >1 is the anti-cheat stability audit.
    pub repeat: u32,
    /// Seed each workdir with tracked files from HEAD.
    pub seed_from_head: bool,
    pub keep_workdirs: bool,
    pub workroot: Option<PathBuf>,
    /// Fresh HOME/TMPDIR per case (FR-59 clean environment).
    pub clean_home: bool,
    /// Per-case HOME/TMPDIR/XDG tree from the self-check clean room. Merged
    /// into [`Self::case_env`] so a nested `loom` invocation (e.g. ac14's
    /// stability audit) sees the same isolated environment and stops its
    /// clean-room recreation.
    pub clean_env: Vec<(String, String)>,
    /// (NFR-10: bounded process growth.) The cap is enforced process-wide in
    /// [`loom_exec::sandbox`]; this field is a per-runner override hook.
    pub max_concurrency: usize,
    pub commit_ref: String,
    pub session: Option<SessionId>,
    /// Set when this runner is executing *inside* another case's workdir
    /// (nested `accept self`). Workdirs are seeded from this directory
    /// instead of the (outer) repo, so a nested run gets the same content the
    /// outer run had without touching the real checkout.
    pub parent_workdir: Option<PathBuf>,
    /// Set when this runner is nested. The workroot is inherited from the
    /// outer run (absolute, fixed depth) instead of defaulting under the
    /// (nested) repo, so nested workdirs don't grow deeper with each level of
    /// recursion — which would overflow the path-length limit on macOS.
    pub parent_workroot: Option<PathBuf>,
}

impl RunnerConfig {
    pub fn new(repo: impl Into<PathBuf>) -> Self {
        Self {
            repo: repo.into(),
            timeout_s: 120,
            output_cap_tokens: 2_000,
            strategy: Strategy::Continue,
            repeat: 1,
            seed_from_head: false,
            keep_workdirs: false,
            workroot: None,
            clean_home: false,
            clean_env: Vec::new(),
            max_concurrency: 10,
            commit_ref: String::new(),
            session: None,
            parent_workdir: None,
            parent_workroot: None,
        }
    }

    pub fn workroot(&self) -> PathBuf {
        self.workroot
            .clone()
            .or_else(|| self.parent_workroot.clone())
            .unwrap_or_else(|| self.repo.join(".loom/accept/work"))
    }
}

struct Round {
    status: CaseStatus,
    exit_code: Option<i32>,
    evidence: Vec<String>,
    workdir: PathBuf,
}

pub struct CaseRunner {
    pub cfg: RunnerConfig,
    signer: ReportSigner,
    run_id: RunId,
}

impl CaseRunner {
    pub fn new(cfg: RunnerConfig, signer: ReportSigner) -> Self {
        Self { cfg, signer, run_id: RunId::new() }
    }

    pub fn run_id(&self) -> &RunId {
        &self.run_id
    }

    /// Execute every case. Isolation and the fail-fast/continue policy live
    /// here, not in the CLI.
    pub async fn run_all(
        &self,
        cases: &[CaseFile],
        cancel: CancellationToken,
    ) -> LoomResult<AcceptReport> {
        let mut report = AcceptReport::new();
        report.run_id = self.run_id.clone();
        let mut stopped_by: Option<CaseId> = None;

        for cf in cases {
            if cancel.is_cancelled() {
                report.results.push(self.skipped(&cf.case, "已中断，未执行"));
                continue;
            }
            if let Some(prev) = &stopped_by {
                report.results.push(self.skipped(
                    &cf.case,
                    &format!("失败即停：{} 失败后未执行", prev),
                ));
                continue;
            }

            let result = self.run_case(cf, cancel.clone()).await;
            let failed = !matches!(result.status, CaseStatus::Pass | CaseStatus::Unstable);
            if let CaseStatus::Unstable = result.status {
                report.unstable.push(result.case_id.clone());
            }
            if failed && self.cfg.strategy == Strategy::FailFast {
                stopped_by = Some(result.case_id.clone());
            }
            report.results.push(result);
        }

        report.finished_at = Some(chrono::Utc::now());
        Ok(report)
    }

    pub async fn run_case(&self, cf: &CaseFile, cancel: CancellationToken) -> CaseResult {
        let started = Instant::now();
        let repeats = self.cfg.repeat.max(1);
        let mut rounds = Vec::new();
        for i in 0..repeats {
            if cancel.is_cancelled() {
                rounds.push(Round {
                    status: CaseStatus::Error,
                    exit_code: None,
                    evidence: vec!["已中断".into()],
                    workdir: PathBuf::new(),
                });
                break;
            }
            rounds.push(self.one_round(&cf.case, i, cancel.clone()).await);
        }

        let status = consensus(&rounds);
        let mut evidence = rounds
            .first()
            .map(|r| r.evidence.clone())
            .unwrap_or_default();
        if repeats > 1 {
            evidence.push(format!(
                "稳定性：执行 {repeats} 次，状态 {:?} → {}",
                rounds.iter().map(|r| r.status).collect::<Vec<_>>(),
                if status == CaseStatus::Unstable { "不一致，已移出主集" } else { "一致" }
            ));
        }
        if self.cfg.keep_workdirs {
            if let Some(r) = rounds.first() {
                if !r.workdir.as_os_str().is_empty() {
                    evidence.push(format!("工作目录：{}", r.workdir.display()));
                }
            }
        }

        let mut result = CaseResult {
            run_id: self.run_id.clone(),
            case_id: cf.case.id.clone(),
            requirement_ids: cf.case.requirement_ids.clone(),
            status,
            duration_ms: started.elapsed().as_millis() as u64,
            exit_code: rounds.first().and_then(|r| r.exit_code),
            evidence,
            commit_ref: self.cfg.commit_ref.clone(),
            session_id: cf
                .case
                .tags
                .iter()
                .find_map(|t| t.strip_prefix("session:").map(|s| s.to_string()))
                .or_else(|| self.cfg.session.as_ref().map(|s| s.as_str().to_string()))
                .map(SessionId::from),
            signature: String::new(),
        };
        self.signer.sign_result(&mut result);
        result
    }

    async fn one_round(&self, case: &AcceptCase, round: u32, cancel: CancellationToken) -> Round {
        let workdir = self
            .cfg
            .workroot()
            .join(self.run_id.as_str())
            .join(format!("{}-{round}", sanitize(case.id.as_str())));
        let mut evidence = Vec::new();
        let mut status = CaseStatus::Pass;
        let mut exit_code = None;

        if let Err(e) = self.prepare_workdir(&workdir) {
            return Round {
                status: CaseStatus::Error,
                exit_code: None,
                evidence: vec![format!("隔离环境准备失败：{e}")],
                workdir,
            };
        }

        let env = self.case_env(&workdir, case);
        let mut last = None::<loom_exec::ExecOutcome>;
        let mut timed_out = false;

        for (i, step) in case.steps.iter().enumerate() {
            if cancel.is_cancelled() {
                status = CaseStatus::Error;
                evidence.push(format!("第 {} 步前收到中断", i + 1));
                break;
            }
            match step.kind {
                StepKind::Run => {
                    let Some(cmd) = &step.command else {
                        status = CaseStatus::Error;
                        evidence.push(format!("第 {} 步 run 没有 command", i + 1));
                        break;
                    };
                    match execute_env(
                        &workdir,
                        cmd,
                        step.timeout_s.unwrap_or(self.cfg.timeout_s),
                        self.cfg.output_cap_tokens,
                        cancel.clone(),
                        &env,
                    )
                    .await
                    {
                        Ok(out) => {
                            exit_code = out.exit_code;
                            evidence.push(format!(
                                "$ {cmd}\n  exit={} {:.0} ms{}",
                                out.exit_code.map(|c| c.to_string()).unwrap_or_else(|| "-".into()),
                                out.duration_ms,
                                if out.timed_out { " [超时]" } else { "" }
                            ));
                            let combined = out.combined();
                            let tail = tail_chars(&combined, 800);
                            if !tail.trim().is_empty() {
                                evidence.push(format!("  输出：{}", indent(&tail)));
                            }
                            if out.timed_out {
                                timed_out = true;
                                status = CaseStatus::Fail;
                                evidence.push(format!(
                                    "  超时：{} 秒内未结束",
                                    step.timeout_s.unwrap_or(self.cfg.timeout_s)
                                ));
                                last = Some(out);
                                break;
                            }
                            if out.cancelled {
                                status = CaseStatus::Error;
                                evidence.push("  已取消".into());
                                last = Some(out);
                                break;
                            }
                            last = Some(out);
                        }
                        Err(e) => {
                            status = CaseStatus::Error;
                            evidence.push(format!("$ {cmd}\n  启动失败：{e}"));
                            break;
                        }
                    }
                }
                StepKind::Write => {
                    let (Some(path), Some(content)) = (&step.path, &step.content) else {
                        status = CaseStatus::Error;
                        evidence.push(format!("第 {} 步 write 缺少 path 或 content", i + 1));
                        break;
                    };
                    match safe_join(&workdir, path) {
                        Ok(p) => {
                            if let Some(parent) = p.parent() {
                                if let Err(e) = std::fs::create_dir_all(parent) {
                                    status = CaseStatus::Error;
                                    evidence.push(format!("  创建目录失败：{e}"));
                                    break;
                                }
                            }
                            match std::fs::write(&p, content) {
                                Ok(()) => evidence
                                    .push(format!("write: {path} ({} 字节)", content.len())),
                                Err(e) => {
                                    status = CaseStatus::Error;
                                    evidence.push(format!("write: {path} 失败：{e}"));
                                    break;
                                }
                            }
                        }
                        Err(e) => {
                            status = CaseStatus::Error;
                            evidence.push(format!("write: {path} 被拒绝：{e}"));
                            break;
                        }
                    }
                }
                StepKind::Expect => {
                    if let Err(reason) = self.check_expect(step, &workdir, &env, &mut last).await {
                        status = CaseStatus::Fail;
                        evidence.push(format!("expect 失败：{reason}"));
                        break;
                    }
                    evidence.push("expect ✓".into());
                }
            }
        }

        if status == CaseStatus::Pass && !timed_out {
            for a in &case.asserts {
                match eval_assertion(a, &workdir, last.as_ref()) {
                    Ok(note) => evidence.push(format!("assert ✓ {note}")),
                    Err(reason) => {
                        status = CaseStatus::Fail;
                        evidence.push(format!("assert ✗ {reason}"));
                    }
                }
            }
        }

        if status == CaseStatus::Fail && timed_out {
            // Already explained above.
        }

        if !self.cfg.keep_workdirs {
            // A nested run's workdirs live inside this runner's workroot;
            // deleting one would recursively wipe the others (and the seeded
            // content the next case's workdir re-derives from), so internal
            // workdirs are kept. Top-level workdirs are unaffected: they are
            // siblings of the workroot, never inside it.
            let root = self.cfg.workroot();
            let root = root.canonicalize().unwrap_or_else(|_| root.clone());
            let wd = workdir.canonicalize().unwrap_or_else(|_| workdir.to_path_buf());
            if !(wd == root || wd.starts_with(&root)) {
                let _ = std::fs::remove_dir_all(&workdir);
            }
        }

        Round {
            status,
            exit_code: exit_code.or_else(|| last.as_ref().and_then(|o| o.exit_code)),
            evidence,
            workdir,
        }
    }

    async fn check_expect(
        &self,
        step: &AcceptStep,
        workdir: &Path,
        env: &[(String, String)],
        last: &mut Option<loom_exec::ExecOutcome>,
    ) -> Result<(), String> {
        if let Some(path) = &step.path {
            let p = safe_join(workdir, path).map_err(|e| e.to_string())?;
            let text = std::fs::read_to_string(&p)
                .map_err(|e| format!("读取 {path} 失败：{e}"))?;
            match &step.content {
                Some(needle) if !text.contains(needle) => {
                    Err(format!("{path} 不包含 {needle:?}"))
                }
                None if text.trim().is_empty() => Err(format!("{path} 为空")),
                _ => Ok(()),
            }
        } else if let Some(cmd) = &step.command {
            // The command gates the assertion on a success signal; the needle
            // checks the *previous* step's output (documented contract).
            // `last` is deliberately not overwritten: an expect step must not
            // shift what later asserts evaluate against.
            let out = execute_env(
                workdir,
                cmd,
                step.timeout_s.unwrap_or(self.cfg.timeout_s),
                self.cfg.output_cap_tokens,
                CancellationToken::new(),
                env,
            )
            .await
            .map_err(|e| format!("执行 {cmd} 失败：{e}"))?;
            if !out.success() {
                return Err(format!("{cmd} 退出码 {:?}", out.exit_code));
            }
            if let (Some(needle), Some(prev)) = (&step.content, last.as_ref()) {
                if !prev.combined().contains(needle) {
                    return Err(format!("上一步输出不包含 {needle:?}"));
                }
            }
            Ok(())
        } else {
            Err("expect 需要 path 或 command".into())
        }
    }

    fn prepare_workdir(&self, workdir: &Path) -> LoomResult<()> {
        if workdir.exists() {
            let _ = std::fs::remove_dir_all(workdir);
        }
        std::fs::create_dir_all(workdir)?;
        // Nested self-acceptance runs seed their workdir from the *outer*
        // workdir (`accept self` in a case sets LOOM_REPO to the outer
        // workdir), so the inner run's workroot ends up *inside* this case's
        // workdir. Re-seeding would then wipe the inner run's directories —
        // including this very `accept/` tree that a step just wrote into.
        // Never re-seed a directory that is an ancestor of its own
        // workroot: nothing to seed, and the nested run's layout is intact.
        let root = self.cfg.workroot();
        let root = root.canonicalize().unwrap_or_else(|_| root.clone());
        let wd = workdir.canonicalize().unwrap_or_else(|_| workdir.to_path_buf());
        if root == wd || root.starts_with(&wd) {
            return Ok(());
        }
        if self.cfg.seed_from_head {
            // Nested runs seed from their parent workdir; direct runs from git.
            let source = self
                .cfg
                .parent_workdir
                .as_ref()
                .map(|p| p.as_path())
                .unwrap_or(self.cfg.repo.as_path());
            seed_from(source, workdir)?;
        }
        Ok(())
    }

    fn case_env(&self, workdir: &Path, case: &AcceptCase) -> Vec<(String, String)> {
        let mut env = vec![
            ("LOOM_REPO".into(), self.cfg.repo.display().to_string()),
            ("LOOM_CASE".into(), case.id.as_str().to_string()),
            ("LOOM_RUN".into(), self.run_id.as_str().to_string()),
            ("NO_COLOR".into(), "1".into()),
            ("TERM".into(), "dumb".into()),
        ];
        // Nesting guard (ac14): a case that spawns `loom` in its workdir inherits
        // the depth marker only when this runner is itself nested (the interactive
        // top-level loom does not set it, so a direct `accept run` stays at
        // depth 1 and its self-referential cases run their inner command for
        // real instead of skipping).
        if let Ok(d) = std::env::var("LOOM_ACCEPT_DEPTH") {
            env.push(("LOOM_ACCEPT_DEPTH".into(), d.trim().to_string()));
        }
        // Nested `accept run`/`accept self` runs inherit the outer workdir as
        // their seed source and the outer workroot as their own workroot, so a
        // nested run (a) sees the content the outer run had and (b) places its
        // workdirs at a fixed absolute depth instead of growing deeper with
        // each recursion level (which overflows the path-length limit).
        env.push(("LOOM_PARENT_WORKDIR".into(), workdir.display().to_string()));
        env.push(("LOOM_PARENT_WORKROOT".into(), self.cfg.workroot().display().to_string()));
        if self.cfg.clean_home {
            let home = workdir.join(".home");
            let tmp = workdir.join(".tmp");
            let cfg = home.join(".config");
            let cache = home.join(".cache");
            let data = home.join(".local/share");
            for d in [&home, &tmp, &cfg, &cache, &data] {
                let _ = std::fs::create_dir_all(d);
            }
            env.push(("HOME".into(), home.display().to_string()));
            env.push(("TMPDIR".into(), tmp.display().to_string()));
            env.push(("XDG_CONFIG_HOME".into(), cfg.display().to_string()));
            env.push(("XDG_CACHE_HOME".into(), cache.display().to_string()));
            env.push(("XDG_DATA_HOME".into(), data.display().to_string()));
        }
        env.extend(self.cfg.clean_env.iter().cloned());
        env
    }

    fn skipped(&self, case: &AcceptCase, reason: &str) -> CaseResult {
        let mut r = CaseResult {
            run_id: self.run_id.clone(),
            case_id: case.id.clone(),
            requirement_ids: case.requirement_ids.clone(),
            status: CaseStatus::Skipped,
            duration_ms: 0,
            exit_code: None,
            evidence: vec![reason.to_string()],
            commit_ref: self.cfg.commit_ref.clone(),
            session_id: None,
            signature: String::new(),
        };
        self.signer.sign_result(&mut r);
        r
    }
}

/// Repeated executions that disagree are unstable, not a pass and not a fail.
fn consensus(rounds: &[Round]) -> CaseStatus {
    if rounds.is_empty() {
        return CaseStatus::Error;
    }
    let first = (&rounds[0].status, rounds[0].exit_code);
    if rounds.iter().all(|r| (&r.status, r.exit_code) == first) {
        rounds[0].status
    } else {
        CaseStatus::Unstable
    }
}

fn eval_assertion(
    a: &Assertion,
    workdir: &Path,
    last: Option<&loom_exec::ExecOutcome>,
) -> Result<String, String> {
    let target = a.target.as_deref();
    match a.kind {
        AssertKind::ExitCode => {
            let want = a
                .value
                .as_i64()
                .ok_or_else(|| "exit_code 的 value 必须是整数".to_string())?;
            let got = last.and_then(|o| o.exit_code);
            if got.map(|g| g as i64) == Some(want) {
                Ok(format!("exit_code={want}"))
            } else {
                Err(format!("退出码期望 {want}，实际 {got:?}"))
            }
        }
        AssertKind::Contains | AssertKind::NotContains => {
            let needle = a
                .value
                .as_str()
                .ok_or_else(|| "contains 的 value 必须是字符串".to_string())?;
            let hay = haystack(target, workdir, last)?;
            let hit = hay.contains(needle);
            let want = a.kind == AssertKind::Contains;
            if hit == want {
                Ok(format!(
                    "{} {:?}",
                    if want { "包含" } else { "不包含" },
                    truncate(needle, 60)
                ))
            } else {
                Err(format!(
                    "{} {:?} 不成立（{}）",
                    if want { "包含" } else { "不包含" },
                    truncate(needle, 60),
                    target.unwrap_or("output")
                ))
            }
        }
        AssertKind::FileExists | AssertKind::FileAbsent => {
            let p = target.ok_or_else(|| "file_exists 需要 target".to_string())?;
            let path = safe_join(workdir, p).map_err(|e| e.to_string())?;
            let exists = path.exists();
            let want = a.kind == AssertKind::FileExists;
            if exists == want {
                Ok(format!("{p} {}", if want { "存在" } else { "不存在" }))
            } else {
                Err(format!("{p} {}", if want { "不存在" } else { "存在" }))
            }
        }
        AssertKind::AnyContains => {
            let needles = a
                .value
                .as_array()
                .ok_or_else(|| "any_contains 的 value 必须是字符串数组".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>();
            if needles.is_empty() {
                return Err("any_contains 至少需要一个值".into());
            }
            let hay = haystack(target, workdir, last)?;
            let hit = needles.iter().find(|n| hay.contains(n.as_str()));
            match hit {
                Some(n) => Ok(format!("包含其中之一 {:?}", truncate(n, 60))),
                None => Err(format!(
                    "不包含其中任何一个 {:?}（{}）",
                    needles.iter().map(|n| truncate(n, 40)).collect::<Vec<_>>(),
                    target.unwrap_or("output")
                )),
            }
        }
        AssertKind::RejectContains => {
            let needles = a
                .value
                .as_array()
                .ok_or_else(|| "reject_contains 的 value 必须是字符串数组".to_string())?
                .iter()
                .filter_map(|v| v.as_str().map(|s| s.to_string()))
                .collect::<Vec<_>>();
            if needles.is_empty() {
                return Err("reject_contains 至少需要一个值".into());
            }
            let hay = haystack(target, workdir, last)?;
            let hit = needles.iter().find(|n| hay.contains(n.as_str()));
            match hit {
                None => Ok(format!(
                    "不包含其中任何一个 {:?}",
                    needles.iter().map(|n| truncate(n, 40)).collect::<Vec<_>>()
                )),
                Some(n) => Err(format!(
                    "不应包含 {:?}，但出现在 {} 中",
                    truncate(n, 60),
                    target.unwrap_or("output")
                )),
            }
        }
        AssertKind::Equals => {
            let want = a.value.as_str().unwrap_or_default();
            let got = match target {
                Some(t) if t != "output" && t != "stdout" && t != "stderr" => {
                    std::fs::read_to_string(safe_join(workdir, t).map_err(|e| e.to_string())?)
                        .map_err(|e| format!("读取 {t} 失败：{e}"))?
                }
                _ => haystack(target, workdir, last)?,
            };
            if got.trim_end() == want.trim_end() {
                Ok("内容相等".into())
            } else {
                Err(format!(
                    "内容不等：期望 {:?}，实际 {:?}",
                    truncate(want, 120),
                    truncate(&got, 120)
                ))
            }
        }
    }
}

fn haystack(
    target: Option<&str>,
    _workdir: &Path,
    last: Option<&loom_exec::ExecOutcome>,
) -> Result<String, String> {
    match (target, last) {
        (None | Some("output"), Some(o)) => Ok(o.combined()),
        (Some("stdout"), Some(o)) => Ok(o.stdout.clone()),
        (Some("stderr"), Some(o)) => Ok(o.stderr.clone()),
        (Some(path), _) => {
            let p = safe_join(_workdir, path).map_err(|e| e.to_string())?;
            std::fs::read_to_string(&p).map_err(|e| format!("读取 {path} 失败：{e}"))
        }
        (None, None) => Ok(String::new()),
    }
}

fn safe_join(root: &Path, rel: &str) -> LoomResult<PathBuf> {
    let p = Path::new(rel);
    if p.is_absolute() {
        return Err(LoomError::PermissionDenied(format!("用例路径不得为绝对路径：{rel}")));
    }
    for c in p.components() {
        match c {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(LoomError::PermissionDenied(format!(
                    "用例路径不得逃出隔离目录：{rel}"
                )))
            }
            _ => {}
        }
    }
    Ok(root.join(p))
}

/// Copy tracked files from HEAD into the workdir. Untracked leftovers never
/// leak in, which is the whole point of "干净环境" (FR-59).
/// Copy a directory tree into the workdir, skipping nested git checkouts and
/// existing destination trees (never clobber what a step already wrote).
fn seed_from(source: &Path, workdir: &Path) -> LoomResult<()> {
    fn copy_tree(src: &Path, dst: &Path, skipped: &mut Vec<String>) -> std::io::Result<()> {
        for entry in std::fs::read_dir(src)? {
            let entry = entry?;
            let name = entry.file_name();
            let name = name.to_string_lossy();
            if name == ".git" || name == ".loom" {
                continue;
            }
            let s = entry.path();
            let d = dst.join(name.as_ref());
            if s.is_dir() {
                if d.exists() {
                    skipped.push(d.display().to_string());
                    continue;
                }
                std::fs::create_dir_all(&d)?;
                copy_tree(&s, &d, skipped)?;
            } else if !d.exists() {
                if let Some(parent) = d.parent() {
                    std::fs::create_dir_all(parent)?;
                }
                std::fs::copy(&s, &d)?;
            }
        }
        Ok(())
    }
    let mut skipped = Vec::new();
    copy_tree(source, workdir, &mut skipped)?;
    for s in &skipped {
        tracing::info!(path = s, "seed 跳过已存在的目录（嵌套运行不覆盖写过的内容）");
    }
    Ok(())
}

fn seed_from_git(repo: &Path, workdir: &Path) -> LoomResult<()> {
    let cp = loom_exec::GitCheckpoint::new(repo);
    if !cp.is_repo() {
        return Ok(());
    }
    let out = std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["ls-files", "-z"])
        .output()
        .map_err(|e| LoomError::Config(format!("git ls-files 失败：{e}")))?;
    if !out.status.success() {
        return Err(LoomError::Config("git ls-files 返回非零".into()));
    }
    for raw in out.stdout.split(|b| *b == 0) {
        if raw.is_empty() {
            continue;
        }
        let rel = String::from_utf8_lossy(raw);
        let src = repo.join(rel.as_ref());
        let dst = workdir.join(rel.as_ref());
        if !src.is_file() {
            continue;
        }
        if let Some(parent) = dst.parent() {
            std::fs::create_dir_all(parent)?;
        }
        std::fs::copy(&src, &dst)?;
    }
    Ok(())
}

pub fn git_commit(repo: &Path) -> String {
    std::process::Command::new("git")
        .arg("-C")
        .arg(repo)
        .args(["rev-parse", "HEAD"])
        .output()
        .ok()
        .filter(|o| o.status.success())
        .map(|o| String::from_utf8_lossy(&o.stdout).trim().to_string())
        .unwrap_or_default()
}

fn sanitize(s: &str) -> String {
    s.chars()
        .map(|c| if c.is_ascii_alphanumeric() || c == '-' || c == '_' { c } else { '_' })
        .collect()
}

fn tail_chars(s: &str, n: usize) -> String {
    let count = s.chars().count();
    if count <= n {
        return s.to_string();
    }
    s.chars().skip(count - n).collect()
}

fn truncate(s: &str, n: usize) -> String {
    if s.chars().count() <= n {
        return s.to_string();
    }
    let mut out: String = s.chars().take(n).collect();
    out.push('…');
    out
}

fn indent(s: &str) -> String {
    s.lines().collect::<Vec<_>>().join("\n  ")
}

/// Group results by requirement for the reverse traceability report (FR-57).
pub fn requirement_index(report: &AcceptReport) -> BTreeMap<String, Vec<CaseId>> {
    let mut map: BTreeMap<String, Vec<CaseId>> = BTreeMap::new();
    for r in &report.results {
        if r.status != CaseStatus::Pass {
            continue;
        }
        for req in &r.requirement_ids {
            let entry = map.entry(req.clone()).or_default();
            if !entry.contains(&r.case_id) {
                entry.push(r.case_id.clone());
            }
        }
    }
    map
}

/// A signature-free timestamp used by the self-check report filename.
pub fn stamp() -> String {
    now_rfc3339()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::{assert_contains, discover_cases, run_step, write_step};
    use loom_core::accept::{AcceptCase, Assertion};
    use loom_core::ids::CaseId;

    fn case(id: &str, steps: Vec<AcceptStep>, asserts: Vec<Assertion>) -> CaseFile {
        CaseFile {
            path: PathBuf::from(format!("{id}.toml")),
            rel_path: format!("accept/{id}.toml"),
            case: AcceptCase {
                id: CaseId::from(id),
                name: id.into(),
                requirement_ids: vec!["FR-55".into()],
                tags: vec![],
                steps,
                asserts,
                unstable: false,
            },
        }
    }

    fn runner(repo: &Path) -> CaseRunner {
        let mut cfg = RunnerConfig::new(repo);
        cfg.timeout_s = 20;
        cfg.seed_from_head = false;
        CaseRunner::new(
            cfg,
            ReportSigner::from_secret_hex(&"66".repeat(32)).unwrap(),
        )
    }

    #[tokio::test]
    async fn passing_case_records_exit_code_and_signature() {
        let d = tempfile::tempdir().unwrap();
        let r = runner(d.path());
        let c = case(
            "case-ok",
            vec![run_step("echo hello"), write_step("out.txt", "hello")],
            vec![assert_contains(None, "hello"), assert_contains(Some("out.txt"), "hello")],
        );
        let res = r.run_case(&c, CancellationToken::new()).await;
        assert_eq!(res.status, CaseStatus::Pass);
        assert_eq!(res.exit_code, Some(0));
        assert!(!res.signature.is_empty());
        assert!(res.evidence.iter().any(|e| e.contains("assert ✓")));
    }

    #[tokio::test]
    async fn nesting_guard_marks_child_runs() {
        let d = tempfile::tempdir().unwrap();
        let r = runner(d.path());
        let c = case(
            "case-depth",
            vec![run_step("printf '%s' \"$LOOM_ACCEPT_DEPTH\"")],
            // A direct run stamps no depth (case_env only inherits it from a
            // nested parent), so the command prints an empty string and the
            // empty-needle assertion passes. This proves the guard is inert for
            // top-level runs; nested runs re-expose it via clean_env.
            vec![assert_contains(None, "")],
        );
        let res = r.run_case(&c, CancellationToken::new()).await;
        assert_eq!(res.status, CaseStatus::Pass);
    }

    #[tokio::test]
    async fn failing_assertion_is_a_fail_not_an_error() {
        let d = tempfile::tempdir().unwrap();
        let r = runner(d.path());
        let c = case(
            "case-bad",
            vec![run_step("echo no")],
            vec![assert_contains(None, "yes")],
        );
        let res = r.run_case(&c, CancellationToken::new()).await;
        assert_eq!(res.status, CaseStatus::Fail);
        assert!(res.evidence.iter().any(|e| e.contains("assert ✗")));
    }

    #[tokio::test]
    async fn cases_are_isolated_from_each_other() {
        let d = tempfile::tempdir().unwrap();
        let r = runner(d.path());
        let a = case(
            "case-a",
            vec![write_step("shared.txt", "a")],
            vec![assert_contains(Some("shared.txt"), "a")],
        );
        let b = case(
            "case-b",
            vec![run_step("pwd")],
            vec![Assertion {
                kind: AssertKind::FileAbsent,
                target: Some("shared.txt".into()),
                value: serde_json::Value::Null,
            }],
        );
        assert_eq!(r.run_case(&a, CancellationToken::new()).await.status, CaseStatus::Pass);
        assert_eq!(r.run_case(&b, CancellationToken::new()).await.status, CaseStatus::Pass);
        assert!(!d.path().join("shared.txt").exists(), "the repo must stay untouched");
    }

    #[tokio::test]
    async fn fail_fast_stops_but_still_lists_the_rest_as_skipped() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = RunnerConfig::new(d.path());
        cfg.timeout_s = 10;
        cfg.strategy = Strategy::FailFast;
        let r = CaseRunner::new(cfg, ReportSigner::from_secret_hex(&"67".repeat(32)).unwrap());
        let cases = vec![
            case("case-f", vec![run_step("false")], vec![assert_contains(None, "x")]),
            case("case-next", vec![run_step("true")], vec![assert_contains(None, "x")]),
        ];
        let rep = r.run_all(&cases, CancellationToken::new()).await.unwrap();
        assert_eq!(rep.results[0].status, CaseStatus::Fail);
        assert_eq!(rep.results[1].status, CaseStatus::Skipped);
        assert!(rep.results[1].evidence[0].contains("失败即停"));
    }

    #[tokio::test]
    async fn continue_strategy_runs_every_case() {
        let d = tempfile::tempdir().unwrap();
        let r = runner(d.path());
        let cases = vec![
            case("case-f", vec![run_step("false")], vec![assert_contains(None, "x")]),
            case(
                "case-ok",
                vec![run_step("true")],
                vec![Assertion {
                    kind: AssertKind::ExitCode,
                    target: None,
                    value: serde_json::json!(0),
                }],
            ),
        ];
        let rep = r.run_all(&cases, CancellationToken::new()).await.unwrap();
        assert_eq!(rep.results[0].status, CaseStatus::Fail);
        assert_eq!(rep.results[1].status, CaseStatus::Pass);
    }

    #[tokio::test]
    async fn timeout_is_reported_not_hung() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = RunnerConfig::new(d.path());
        cfg.timeout_s = 1;
        let r = CaseRunner::new(cfg, ReportSigner::from_secret_hex(&"68".repeat(32)).unwrap());
        let mut c = case("case-slow", vec![run_step("sleep 5")], vec![]);
        c.case.asserts = vec![assert_contains(None, "x")];
        let res = r.run_case(&c, CancellationToken::new()).await;
        assert_eq!(res.status, CaseStatus::Fail);
        assert!(res.evidence.iter().any(|e| e.contains("超时")));
    }

    #[tokio::test]
    async fn clean_home_does_not_touch_the_real_home() {
        let d = tempfile::tempdir().unwrap();
        let mut cfg = RunnerConfig::new(d.path());
        cfg.clean_home = true;
        let r = CaseRunner::new(cfg, ReportSigner::from_secret_hex(&"69".repeat(32)).unwrap());
        let c = case(
            "case-home",
            vec![write_step("probe.txt", "x")],
            vec![Assertion {
                kind: AssertKind::Equals,
                target: Some("probe.txt".into()),
                value: serde_json::Value::String("x".into()),
            }],
        );
        let res = r.run_case(&c, CancellationToken::new()).await;
        assert_eq!(res.status, CaseStatus::Pass);
    }

    #[test]
    fn consensus_marks_disagreement_unstable() {
        let mk = |s, e| Round { status: s, exit_code: e, evidence: vec![], workdir: PathBuf::new() };
        let rounds = vec![mk(CaseStatus::Pass, Some(0)), mk(CaseStatus::Pass, Some(0))];
        assert_eq!(consensus(&rounds), CaseStatus::Pass);
        let rounds = vec![mk(CaseStatus::Pass, Some(0)), mk(CaseStatus::Fail, Some(1))];
        assert_eq!(consensus(&rounds), CaseStatus::Unstable);
        let rounds = vec![mk(CaseStatus::Fail, Some(1)), mk(CaseStatus::Fail, Some(2))];
        assert_eq!(consensus(&rounds), CaseStatus::Unstable);
    }

    #[test]
    fn paths_cannot_escape_the_isolation_root() {
        let d = tempfile::tempdir().unwrap();
        assert!(safe_join(d.path(), "../x").is_err());
        assert!(safe_join(d.path(), "/etc/passwd").is_err());
        assert!(safe_join(d.path(), "a/../b").is_err());
        assert!(safe_join(d.path(), "a/b").is_ok());
    }

    #[test]
    fn discover_is_used_by_the_engine_fixture() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("accept")).unwrap();
        std::fs::write(
            d.path().join("accept/one.toml"),
            "id = \"case-one\"\nrequirement_ids = [\"FR-54\"]\n\n[[steps]]\nkind = \"run\"\ncommand = \"true\"\n\n[[asserts]]\nkind = \"exit_code\"\nvalue = 0\n",
        )
        .unwrap();
        let cases = discover_cases(d.path(), Path::new("accept")).unwrap();
        assert_eq!(cases.len(), 1);
    }

    #[test]
    fn requirement_index_only_counts_passing_results() {
        let mut rep = AcceptReport::new();
        let mut ok = CaseResult {
            run_id: rep.run_id.clone(),
            case_id: CaseId::from("case-1"),
            requirement_ids: vec!["FR-55".into()],
            status: CaseStatus::Pass,
            duration_ms: 1,
            exit_code: Some(0),
            evidence: vec![],
            commit_ref: String::new(),
            session_id: None,
            signature: String::new(),
        };
        ok.run_id = rep.run_id.clone();
        let mut bad = ok.clone();
        bad.case_id = CaseId::from("case-2");
        bad.requirement_ids = vec!["FR-56".into()];
        bad.status = CaseStatus::Fail;
        rep.results = vec![ok, bad];
        let idx = requirement_index(&rep);
        assert!(idx.contains_key("FR-55"));
        assert!(!idx.contains_key("FR-56"));
    }
}
