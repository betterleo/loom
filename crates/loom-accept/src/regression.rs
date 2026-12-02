//! Self-acceptance (FR-59): clean environment, one command, reproducible
//! verdicts, and automatic freezing of failures as regression cases.
//!
//! "Clean" here means a fresh HOME/TMPDIR/XDG tree per case, seeded from
//! tracked files at HEAD. It deliberately is not a container: this runs on a
//! developer laptop and the trade-off is documented in the README.

use std::path::{Path, PathBuf};

use loom_core::accept::{AcceptCase, AcceptReport, CaseStatus};
use loom_core::ids::SessionId;
use loom_core::{LoomError, LoomResult};

use crate::case::{discover_cases, regression_variant, render_case_toml, CaseFile};
use crate::coverage::{gate, CoverageGate};
use crate::report::{write_report, StoredReport};
use crate::run::{git_commit, CaseRunner, RunnerConfig, Strategy};
use crate::sign::ReportSigner;

pub const REGRESSION_DIR: &str = ".loom/accept/regressions";

/// A throwaway environment root. Each case additionally gets its own HOME via
/// `RunnerConfig::clean_home`.
#[derive(Debug, Clone)]
pub struct CleanRoom {
    pub root: PathBuf,
    pub home: PathBuf,
    pub tmp: PathBuf,
}

impl CleanRoom {
    pub fn create(repo: &Path, run_id: &str) -> LoomResult<Self> {
        let root = repo.join(".loom/accept/clean").join(run_id);
        let home = root.join("home");
        let tmp = root.join("tmp");
        for d in [&root, &home, &tmp] {
            std::fs::create_dir_all(d)?;
        }
        Ok(Self { root, home, tmp })
    }

    pub fn env(&self) -> Vec<(String, String)> {
        vec![
            ("HOME".into(), self.home.display().to_string()),
            ("TMPDIR".into(), self.tmp.display().to_string()),
            ("XDG_CONFIG_HOME".into(), self.home.join(".config").display().to_string()),
            ("XDG_CACHE_HOME".into(), self.home.join(".cache").display().to_string()),
            ("XDG_DATA_HOME".into(), self.home.join(".local/share").display().to_string()),
            ("NO_COLOR".into(), "1".into()),
        ]
    }

    pub fn cleanup(&self) {
        let _ = std::fs::remove_dir_all(&self.root);
    }
}

#[derive(Debug, Clone)]
pub struct SelfCheckConfig {
    pub cases_dir: PathBuf,
    pub threshold: f64,
    pub repeat: u32,
    pub timeout_s: u64,
    pub fail_fast: bool,
    pub seed_from_head: bool,
    pub keep_workdirs: bool,
    pub session: Option<SessionId>,
    /// Set when this self-check runs inside another case's workdir (nested
    /// `accept self`). Workdirs are seeded from this directory instead of the
    /// (outer) repo, so a nested self-check gets the same content the outer
    /// run had, and the `accept/` suite is discoverable from the CWD.
    pub parent_workdir: Option<PathBuf>,
    /// Inherited workroot for nested self-checks: keeps nested workdirs at a
    /// fixed absolute depth instead of growing deeper with each recursion
    /// level (which overflows the path-length limit on macOS).
    pub workroot: Option<PathBuf>,
}

impl SelfCheckConfig {
    pub fn new(cases_dir: impl Into<PathBuf>) -> Self {
        Self {
            cases_dir: cases_dir.into(),
            // The suite ships 78 requirements; a release gate at 70% is the
            // documented floor, and a full green run clears it.
            threshold: 0.70,
            repeat: 1,
            timeout_s: 120,
            fail_fast: false,
            seed_from_head: true,
            keep_workdirs: false,
            session: None,
            parent_workdir: None,
            workroot: None,
        }
    }
}

pub struct SelfCheckResult {
    pub report: AcceptReport,
    pub stored: StoredReport,
    pub gate: CoverageGate,
    pub regressions: Vec<PathBuf>,
    pub cases_run: usize,
    pub clean_room: CleanRoom,
}

impl SelfCheckResult {
    pub fn exit_code(&self) -> i32 {
        let (_, fail, _) = self.report.counts();
        if fail > 0 || self.gate.blocked {
            loom_core::exit::FAIL
        } else {
            loom_core::exit::OK
        }
    }

    pub fn explain(&self) -> String {
        let mut s = self.report.render_text();
        s.push('\n');
        s.push_str(&self.gate.explain());
        if !self.regressions.is_empty() {
            s.push_str(&format!(
                "已固化 {} 条回归用例：{}\n",
                self.regressions.len(),
                self.regressions
                    .iter()
                    .map(|p| p.display().to_string())
                    .collect::<Vec<_>>()
                    .join(", ")
            ));
        }
        s.push_str(&format!(
            "报告：{}\n文本：{}\n",
            self.stored.json_path.display(),
            self.stored.text_path.display()
        ));
        s
    }
}

/// One command: discover, run in a clean environment, sign, gate, freeze
/// failures. No prompts, no network, no dependence on the developer's home.
pub async fn self_check(
    repo: &Path,
    cfg: SelfCheckConfig,
    cancel: tokio_util::sync::CancellationToken,
) -> LoomResult<SelfCheckResult> {
    let cases = discover_cases(repo, &cfg.cases_dir)?;
    if cases.is_empty() {
        return Err(LoomError::Config(format!(
            "用例目录 {} 下没有用例；自验收至少需要一条",
            repo.join(&cfg.cases_dir).display()
        )));
    }

    let signer = ReportSigner::load_or_create(repo)?;
    let mut rc = RunnerConfig::new(repo);
    rc.timeout_s = cfg.timeout_s;
    rc.strategy = if cfg.fail_fast { Strategy::FailFast } else { Strategy::Continue };
    rc.repeat = cfg.repeat;
    rc.seed_from_head = cfg.seed_from_head;
    rc.keep_workdirs = cfg.keep_workdirs;
    rc.clean_home = true;
    rc.commit_ref = git_commit(repo);
    rc.session = cfg.session.clone();
    rc.parent_workdir = cfg.parent_workdir.clone();
    rc.workroot = cfg.workroot.clone();

    let mut runner = CaseRunner::new(rc, signer.clone());
    let clean_room = CleanRoom::create(repo, runner.run_id().as_str())?;
    let mut env = clean_room.env();
    // A `self` run is always a nesting layer: self-referential cases (ac14's
    // 10x audit, fr59's nested self) must detect this and skip their inner
    // recursion, or the suite would recurse into itself. The interactive
    // top-level loom does not set LOOM_ACCEPT_DEPTH, so only self runs stamp it.
    env.push(("LOOM_ACCEPT_DEPTH".into(), "1".to_string()));
    runner.cfg.clean_env = env;
    let report = runner.run_all(&cases, cancel).await?;

    let stored = write_report(repo, &report, &signer)?;
    let cov = gate(&report, cfg.threshold);
    let regressions = freeze_failures(repo, &cases, &report)?;

    if !cfg.keep_workdirs {
        clean_room.cleanup();
    }

    Ok(SelfCheckResult {
        cases_run: cases.len(),
        report,
        stored,
        gate: cov,
        regressions,
        clean_room,
    })
}

/// FR-59: a failed case becomes a regression case automatically. The file is a
/// normal case file, so it enters the next run through the same discovery path
/// as everything else — no special "regression runner" to rot.
pub fn freeze_failures(
    repo: &Path,
    cases: &[CaseFile],
    report: &AcceptReport,
) -> LoomResult<Vec<PathBuf>> {
    let mut out = Vec::new();
    for result in &report.results {
        if matches!(result.status, CaseStatus::Pass | CaseStatus::Skipped) {
            continue;
        }
        let Some(cf) = cases.iter().find(|c| c.case.id == result.case_id) else {
            continue;
        };
        if let Some(p) = freeze_one(repo, &cf.case, &report.run_id, &result.evidence)? {
            out.push(p);
        }
    }
    Ok(out)
}

pub fn freeze_one(
    repo: &Path,
    case: &AcceptCase,
    run_id: &loom_core::ids::RunId,
    evidence: &[String],
) -> LoomResult<Option<PathBuf>> {
    let dir = repo.join(REGRESSION_DIR);
    std::fs::create_dir_all(&dir)?;
    let variant = regression_variant(case, run_id.as_str());
    let path = dir.join(format!("{}.toml", variant.id));
    if path.exists() {
        return Ok(None);
    }

    let mut text = format!(
        "# 由 loom accept self 自动固化；run={run_id}\n\
         # 失败证据（前 5 条）：\n"
    );
    for e in evidence.iter().take(5) {
        for line in e.lines().take(3) {
            text.push_str(&format!("#   {line}\n"));
        }
    }
    text.push('\n');
    text.push_str(&render_case_toml(&variant));
    std::fs::write(&path, text)?;
    Ok(Some(path))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::case::run_step;
    use loom_core::accept::{AcceptCase, Assertion, CaseResult};
    use loom_core::ids::{CaseId, RunId};

    fn case(id: &str) -> AcceptCase {
        AcceptCase {
            id: CaseId::from(id),
            name: "示例".into(),
            requirement_ids: vec!["FR-59".into()],
            tags: vec![],
            steps: vec![run_step("false")],
            asserts: vec![Assertion {
                kind: loom_core::accept::AssertKind::ExitCode,
                target: None,
                value: serde_json::json!(0),
            }],
            unstable: false,
        }
    }

    #[test]
    fn frozen_regression_is_a_valid_case_file() {
        let d = tempfile::tempdir().unwrap();
        let run = RunId::new();
        let p = freeze_one(d.path(), &case("case-x"), &run, &["run: false → exit 1".into()])
            .unwrap()
            .unwrap();
        assert!(p.exists());
        let text = std::fs::read_to_string(&p).unwrap();
        assert!(text.contains("自动固化"));
        let parsed = AcceptCase::parse_toml(&text).unwrap();
        assert_eq!(parsed.id.as_str(), "reg-x");
        assert_eq!(parsed.requirement_ids, vec!["FR-59"]);
        assert!(parsed.tags.iter().any(|t| t == "regression"));
    }

    #[test]
    fn freezing_twice_does_not_create_a_duplicate() {
        let d = tempfile::tempdir().unwrap();
        let run = RunId::new();
        let first = freeze_one(d.path(), &case("case-y"), &run, &[]).unwrap();
        let second = freeze_one(d.path(), &case("case-y"), &run, &[]).unwrap();
        assert!(first.is_some());
        assert!(second.is_none());
    }

    #[test]
    fn only_failures_are_frozen() {
        let d = tempfile::tempdir().unwrap();
        let mut rep = AcceptReport::new();
        let run_id: RunId = rep.run_id.clone();
        rep.results.push(CaseResult {
            run_id: run_id.clone(),
            case_id: CaseId::from("case-ok"),
            requirement_ids: vec!["FR-59".into()],
            status: CaseStatus::Pass,
            duration_ms: 1,
            exit_code: Some(0),
            evidence: vec![],
            commit_ref: String::new(),
            session_id: None,
            signature: String::new(),
        });
        rep.results.push(CaseResult {
            run_id: run_id.clone(),
            case_id: CaseId::from("case-bad"),
            requirement_ids: vec!["FR-59".into()],
            status: CaseStatus::Fail,
            duration_ms: 1,
            exit_code: Some(1),
            evidence: vec!["assert ✗".into()],
            commit_ref: String::new(),
            session_id: None,
            signature: String::new(),
        });
        let cases = vec![
            CaseFile { path: PathBuf::from("a"), rel_path: "a".into(), case: case("case-ok") },
            CaseFile { path: PathBuf::from("b"), rel_path: "b".into(), case: case("case-bad") },
        ];
        let frozen = freeze_failures(d.path(), &cases, &rep).unwrap();
        assert_eq!(frozen.len(), 1);
        assert!(frozen[0].to_string_lossy().contains("reg-bad"));
    }

    #[test]
    fn clean_room_provides_an_isolated_home() {
        let d = tempfile::tempdir().unwrap();
        let room = CleanRoom::create(d.path(), "run-1").unwrap();
        let env = room.env();
        let home = env.iter().find(|(k, _)| k == "HOME").unwrap();
        assert!(home.1.starts_with(d.path().to_string_lossy().as_ref()));
        assert!(room.home.is_dir());
        assert!(room.tmp.is_dir());
        room.cleanup();
        assert!(!room.root.exists());
    }

    #[test]
    fn empty_suite_is_refused() {
        let d = tempfile::tempdir().unwrap();
        std::fs::create_dir_all(d.path().join("accept")).unwrap();
        let cfg = SelfCheckConfig::new("accept");
        let rt = tokio::runtime::Runtime::new().unwrap();
        let err = match rt.block_on(self_check(
            d.path(),
            cfg,
            tokio_util::sync::CancellationToken::new(),
        )) {
            Ok(_) => panic!("空用例集不应通过"),
            Err(e) => e,
        };
        assert!(err.to_string().contains("没有用例"));
    }
}
