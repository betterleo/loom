//! `loom accept` — run cases, self-check, verify, coverage, keys, authoring.

use std::path::{Path, PathBuf};

use loom_accept::report::write_report;
use loom_accept::{
    discover_cases, gate, git_commit, latest_report, load_signed, render_text,
    verify_report, CaseRunner, ReportSigner, RunnerConfig, SelfCheckConfig,
    Strategy,
};
use loom_core::accept::{AcceptCase, AcceptStep, AssertKind, Assertion, StepKind};
use loom_core::ids::CaseId;
use loom_core::{exit, LoomError, LoomResult};
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::cli::{AcceptArgs, AcceptCmd};
use crate::ctx::{find_repo_root, Options};
use crate::render;

pub async fn run(opts: Options, args: AcceptArgs) -> LoomResult<i32> {
    let repo = resolve_repo(&opts)?;
    match args.cmd {
        AcceptCmd::Run {
            cases,
            repeat,
            fail_fast,
            keep_workdirs,
        } => {
            run_cases(&repo, opts, &cases, repeat, fail_fast, keep_workdirs).await
        }
        AcceptCmd::SelfCheck { cases, threshold, repeat, fail_fast, keep_workdirs } => {
            self_check(&repo, opts, &cases, threshold, repeat, fail_fast, keep_workdirs).await
        }
        AcceptCmd::Verify { path } => verify(&repo, path.as_deref()),
        AcceptCmd::Coverage { path, threshold } => coverage(&repo, path.as_deref(), threshold),
        AcceptCmd::Summary { path, threshold } => summary(&repo, path.as_deref(), threshold),
        AcceptCmd::Key => key(&repo),
        AcceptCmd::New { id, requirements, dir } => new_case(&repo, &id, requirements, &dir),
    }
}

fn resolve_repo(opts: &Options) -> LoomResult<PathBuf> {
    match &opts.repo {
        Some(p) => {
            let p = if p.is_absolute() {
                p.clone()
            } else {
                std::env::current_dir()?.join(p)
            };
            Ok(std::fs::canonicalize(&p).unwrap_or(p))
        }
        None => find_repo_root(),
    }
}

async fn run_cases(
    repo: &Path,
    opts: Options,
    cases_dir: &Path,
    repeat: u32,
    fail_fast: bool,
    keep_workdirs: bool,
) -> LoomResult<i32> {
    let cases = discover_cases(repo, cases_dir)?;
    if cases.is_empty() {
        return Err(LoomError::Config(format!(
            "用例目录 {} 下没有 .toml 用例",
            repo.join(cases_dir).display()
        )));
    }

    let signer = ReportSigner::load_or_create(repo)?;
    let mut cfg = RunnerConfig::new(repo);
    cfg.strategy = if fail_fast { Strategy::FailFast } else { Strategy::Continue };
    cfg.repeat = repeat.max(1);
    cfg.keep_workdirs = keep_workdirs;
    cfg.commit_ref = git_commit(repo);
    // Nested `accept run` (a case invoking loom from its workdir): the outer
    // runner sets LOOM_PARENT_WORKDIR, so nested runs seed workdirs from the
    // outer workdir's content instead of the real checkout.
    if let Ok(p) = std::env::var("LOOM_PARENT_WORKDIR") {
        cfg.parent_workdir = Some(std::path::PathBuf::from(p));
    }
    if let Ok(p) = std::env::var("LOOM_PARENT_WORKROOT") {
        cfg.workroot = Some(std::path::PathBuf::from(p));
    }
    // `accept run` always stamps LOOM_ACCEPT_DEPTH on its children so
    // self-referential cases (fr59, ac14) skip their inner recursion.
    // When nested, inherit the parent's depth; otherwise default to 1.
    let depth = std::env::var("LOOM_ACCEPT_DEPTH")
        .map(|d| d.trim().to_string())
        .unwrap_or_else(|_| "1".into());
    cfg.clean_env = vec![("LOOM_ACCEPT_DEPTH".into(), depth)];

    let runner = CaseRunner::new(cfg, signer.clone());
    render::note(&format!(
        "运行 {} 个用例（run {}，repeat {}）…",
        cases.len(),
        runner.run_id(),
        repeat.max(1)
    ));
    let report = runner.run_all(&cases, CancellationToken::new()).await?;
    let stored = write_report(repo, &report, &signer)?;

    if opts.json {
        println!("{}", serde_json::to_string_pretty(&report)?);
        render::note(&format!("报告：{}", stored.json_path.display()));
    } else {
        print!("{}", render_text(&report));
        render::note(&format!("\n报告已签名：{}", stored.json_path.display()));
    }

    let (_, fail, _) = report.counts();
    Ok(if fail > 0 { exit::FAIL } else { exit::OK })
}

async fn self_check(
    repo: &Path,
    opts: Options,
    cases_dir: &Path,
    threshold: f64,
    repeat: u32,
    fail_fast: bool,
    keep_workdirs: bool,
) -> LoomResult<i32> {
    if !(0.0..=1.0).contains(&threshold) {
        return Err(LoomError::Config(format!(
            "覆盖率阈值 {threshold} 应在 0..1 之间"
        )));
    }
    let mut cfg = SelfCheckConfig::new(cases_dir.to_path_buf());
    cfg.threshold = threshold;
    cfg.repeat = repeat.max(1);
    cfg.fail_fast = fail_fast;
    cfg.keep_workdirs = keep_workdirs;
    // Nested `accept self` (a case invoking loom from its workdir): the outer
    // runner sets LOOM_PARENT_WORKDIR (seed source) and LOOM_PARENT_WORKROOT
    // (workroot inheritance, keeping nested workdirs at a fixed depth).
    if let Ok(p) = std::env::var("LOOM_PARENT_WORKDIR") {
        cfg.parent_workdir = Some(std::path::PathBuf::from(p));
    }
    if let Ok(p) = std::env::var("LOOM_PARENT_WORKROOT") {
        cfg.workroot = Some(std::path::PathBuf::from(p));
    }

    render::note("干净环境自验收：独立 workdir + fresh HOME/TMPDIR…");
    let result = loom_accept::self_check(repo, cfg, CancellationToken::new()).await?;

    if opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "run_id": result.report.run_id.as_str(),
                "cases": result.cases_run,
                "counts": result.report.counts(),
                "gate": {
                    "threshold": result.gate.threshold,
                    "ratio": result.gate.coverage.ratio,
                    "covered": result.gate.coverage.covered,
                    "total": result.gate.coverage.total,
                    "blocked": result.gate.blocked,
                },
                "report": result.stored.json_path.display().to_string(),
                "regressions": result.regressions.iter().map(|p| p.display().to_string()).collect::<Vec<_>>(),
            }))?
        );
    } else {
        print!("{}", result.explain());
    }
    Ok(result.exit_code())
}

fn verify(repo: &Path, path: Option<&Path>) -> LoomResult<i32> {
    let path = match path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => repo.join(p),
        None => latest_report(repo)?,
    };
    let (signed, outcome) = verify_report(repo, &path)?;
    println!("报告 {}", path.display());
    println!("run   {}", signed.report.run_id);
    println!("key   {}", signed.key_id);
    println!("{}", outcome.explain());
    Ok(if outcome.ok() { exit::OK } else { exit::FAIL })
}

fn coverage(repo: &Path, path: Option<&Path>, threshold: f64) -> LoomResult<i32> {
    let path = match path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => repo.join(p),
        None => latest_report(repo)?,
    };
    // Coverage over an unverified report is not evidence, so the signature is
    // checked first and an invalid one fails the command.
    let (_, outcome) = verify_report(repo, &path)?;
    if !outcome.ok() {
        return Err(LoomError::Verify(
            format!("报告签名无效，拒绝计算覆盖：{}", outcome.explain()),
        ));
    }
    let signed = load_signed(&path)?;
    let gate = gate(&signed.report, threshold);
    println!("{}", gate.explain());
    Ok(if gate.blocked { exit::FAIL } else { exit::OK })
}

fn summary(repo: &Path, path: Option<&Path>, threshold: f64) -> LoomResult<i32> {
    let path = match path {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => repo.join(p),
        None => {
            let latest = latest_report(repo)?;
            latest
        }
    };
    let block = loom_accept::run_report_block(&path, threshold)?;
    print!("{block}");
    Ok(exit::OK)
}

fn key(repo: &Path) -> LoomResult<i32> {
    let signer = ReportSigner::load_or_create(repo)?;
    println!("key_id     {}", signer.key_id);
    println!("algorithm  ed25519");
    println!("public     {}", hex::encode(signer.verifying_key().to_bytes()));
    println!("文件       {}", loom_accept::sign::key_path(repo).display());
    println!(
        "CI       设置 {} 为 64 位十六进制私钥可覆盖仓库内密钥",
        loom_accept::KEY_ENV
    );
    Ok(exit::OK)
}

fn new_case(_repo: &Path, id: &str, requirements: Vec<String>, dir: &Path) -> LoomResult<i32> {
    if requirements.is_empty() {
        return Err(LoomError::Config(
            "至少声明一个 --require 需求编号（例如 --require FR-25）".into(),
        ));
    }
    // A relative `--dir` is taken from the current working directory, not the
    // repo root. This is deliberate: when the acceptance runner executes a
    // case in its isolated workdir, `--dir accept` lands the scaffold *inside
    // the workdir* (where the case's own `cat` can read it), never in the real
    // `accept/` suite. An absolute path is used verbatim.
    let dir = if dir.is_absolute() {
        dir.to_path_buf()
    } else {
        std::env::current_dir()?.join(dir)
    };
    std::fs::create_dir_all(&dir)?;
    let path = dir.join(format!("{id}.toml"));
    if path.exists() {
        return Err(LoomError::Config(format!(
            "{} 已存在；换个 id 或先删除",
            path.display()
        )));
    }
    let case = AcceptCase {
        id: CaseId::from_raw(id),
        name: format!("{id}（待编辑）"),
        requirement_ids: requirements,
        tags: vec![],
        steps: vec![AcceptStep {
            kind: StepKind::Run,
            command: Some("echo replace-me-with-a-real-check".into()),
            path: None,
            content: None,
            timeout_s: None,
        }],
        asserts: vec![Assertion {
            kind: AssertKind::ExitCode,
            target: None,
            value: json!(0),
        }],
        unstable: false,
    };
    case.validate().map_err(LoomError::Config)?;
    let body = loom_accept::render_case_toml(&case);
    loom_core::util::atomic_write(&path, body.as_bytes())?;
    render::note(&format!("已创建用例 {}", path.display()));
    Ok(exit::OK)
}
