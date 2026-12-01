//! `loom ask`, `plan`, `run`, `resume`, `sessions`.

use std::path::Path;

use loom_agent::AskReply;
use loom_core::event::EventKind;
use loom_core::ids::SessionId;
use loom_core::plan::Plan;
use loom_core::{exit, LoomError, LoomResult};
use loom_exec::SessionProgress;
use serde_json::json;
use tokio_util::sync::CancellationToken;

use crate::cli::{AskArgs, PlanArgs, ResumeArgs, RunArgs};
use crate::cmds::exit_code_for;
use crate::ctx::Ctx;
use crate::render;

// ---------------------------------------------------------------- ask

pub async fn ask(ctx: Ctx, args: AskArgs) -> LoomResult<i32> {
    let task = args.task.join(" ");
    let session = match &args.session {
        Some(id) => SessionId::from_raw(id.clone()),
        None => ctx.new_session(&task)?,
    };

    let mut agent = ctx
        .agent()
        .with_approver(ctx.approver())
        .with_system_prompt(loom_agent::worker::ask_system_prompt());
    if args.no_index {
        agent.index = None;
    }

    let reply: AskReply = if ctx.opts.json {
        agent.ask(&session, &task).await?
    } else {
        let show_thinking = args.show_thinking && !ctx.opts.quiet;
        let mut first = true;
        agent
            .ask_stream_with_history(&session, &task, &[], |ev| match ev {
                loom_core::message::StreamEvent::Delta(d) => {
                    if first {
                        first = false;
                    }
                    print!("{d}");
                    use std::io::Write;
                    let _ = std::io::stdout().flush();
                }
                loom_core::message::StreamEvent::Thinking(t) if show_thinking => {
                    eprint!("\x1b[2m{t}\x1b[0m");
                }
                _ => {}
            })
            .await?
    };

    if ctx.opts.json {
        let value = json!({
            "session": session.as_str(),
            "text": reply.text,
            "thinking": reply.thinking,
            "usage": {
                "prompt_tokens": reply.usage.prompt_tokens,
                "completion_tokens": reply.usage.completion_tokens,
                "total_tokens": reply.usage.total_tokens,
                "seconds": reply.usage.seconds,
            },
            "chunks": reply.chunks_used,
            "retrieval_notes": reply.retrieval_notes,
        });
        println!("{}", serde_json::to_string_pretty(&value)?);
    } else {
        if !reply.text.ends_with('\n') {
            println!();
        }
        if args.explain {
            render::note("\n上下文装配：");
            for line in loom_agent::session::segment_lines(&reply.assembled.segments) {
                render::note(&format!("  {line}"));
            }
            for note in &reply.retrieval_notes {
                render::note(&format!("  检索：{note}"));
            }
        }
        if !ctx.opts.quiet {
            let cu = ctx.settings.cu.compute(&reply.usage);
            render::note(&format!(
                "会话 {} · {} 片段 · {} 输入 / {} 输出 token · {:.1}s · {:.2} CU",
                session,
                reply.chunks_used,
                reply.usage.prompt_tokens,
                reply.usage.completion_tokens,
                reply.usage.seconds,
                cu
            ));
        }
    }

    if let Ok(events) = ctx.db.load_events(&session) {
        let _ = ctx.mirror_events(&session, &events);
    }
    ctx.end_session(&session, "done");
    Ok(exit::OK)
}

// ---------------------------------------------------------------- plan

pub async fn plan(ctx: Ctx, args: PlanArgs) -> LoomResult<i32> {
    let task = args.task.join(" ");
    if task.trim().is_empty() {
        return Err(LoomError::Rejected("任务描述为空".into()));
    }
    let session = ctx.new_session(&task)?;
    let agent = ctx.agent();

    render::note(&format!("正在为会话 {} 生成计划…", session));
    let draft = agent.plan(&task).await?;
    let mut plan = draft.plan;
    render::print_plan(&plan);
    if draft.repaired {
        render::note("模型输出不合约，已自动修复为合法计划。");
    }
    if !ctx.opts.quiet {
        render::note(&format!(
            "预估 {:.2} CU；预算 {:.2} CU，剩余 {:.2} CU",
            plan.estimated_cu,
            ctx.settings.budget.limit,
            ctx.budget_remaining(&session)
        ));
    }

    let confirmed = ctx.opts.yes || render::confirm("执行前需要确认：接受这份计划吗？");
    if confirmed {
        plan.confirmed = true;
        plan.confirmed_by = Some("user".into());
    }

    ctx.append(
        &session,
        EventKind::PlanCreated,
        json!({
            "plan_id": plan.id.as_str(),
            "task": plan.task,
            "steps": plan.steps.len(),
            "estimated_cu": plan.estimated_cu,
            "confirmed": plan.confirmed,
        }),
    );
    let saved = save_plan(&ctx, &session, &plan, args.out.as_deref())?;
    render::note(&format!("已保存：{}", saved.display()));

    if !confirmed {
        render::note("未确认的计划不会被执行；运行 `loom run --plan <文件>` 前会再次询问。");
    }

    if let Ok(events) = ctx.db.load_events(&session) {
        let _ = ctx.mirror_events(&session, &events);
    }
    ctx.end_session(&session, "done");
    Ok(exit::OK)
}

// ---------------------------------------------------------------- run

pub async fn run(ctx: Ctx, args: RunArgs) -> LoomResult<i32> {
    let task = args.task.join(" ");
    if args.plan.is_none() && task.trim().is_empty() {
        return Err(LoomError::Rejected(
            "需要任务描述或 --plan；例如 `loom run \"修复构建失败\"`".into(),
        ));
    }

    let session = match &args.session {
        Some(id) => SessionId::from_raw(id.clone()),
        None => ctx.new_session(if task.is_empty() { "run" } else { &task })?,
    };

    let mut agent = ctx
        .agent()
        .with_approver(ctx.approver())
        .with_checkpoint_required(!args.allow_non_git)
        .with_command_timeout(ctx.settings.command_timeout_s);
    if !args.allow_non_git && !ctx.repo.join(".git").exists() {
        return Err(LoomError::Config(format!(
            "{} 不是 git 仓库：写步骤无法创建检查点。\n  要么 `git init`，要么加 --allow-non-git 明确放弃可撤销性。",
            ctx.repo.display()
        )));
    }

    let plan = match &args.plan {
        Some(path) => load_plan_file(path)?,
        None => {
            let draft = agent.plan(&task).await?;
            draft.plan
        }
    };

    let plan = confirm_plan(&ctx, &session, plan, &task)?;
    let saved = save_plan(&ctx, &session, &plan, None)?;
    render::note(&format!("计划已保存：{}", saved.display()));

    if args.dry_run {
        render::print_plan(&plan);
        render::note("--dry-run：只展示步骤，不执行。");
        ctx.end_session(&session, "done");
        return Ok(exit::OK);
    }

    let mut progress = if args.session.is_some() {
        SessionProgress::from_events(&ctx.db.load_events(&session)?)
    } else {
        SessionProgress::default()
    };
    if progress.completed_count() > 0 {
        render::note(&format!(
            "从已有进度继续：{} 步已完成，将跳过",
            progress.completed_count()
        ));
    }

    execute(&ctx, &mut agent, &session, &plan, &mut progress).await
}

pub async fn resume(ctx: Ctx, args: ResumeArgs) -> LoomResult<i32> {
    let session = SessionId::from_raw(args.session.clone());
    let row = ctx.db.get_session(&session)?.ok_or_else(|| {
        LoomError::NotFound(format!(
            "会话 {} 不存在；用 `loom sessions` 查看可用会话",
            args.session
        ))
    })?;
    let _ = row;

    let report = loom_agent::recover_session(&ctx.layout, &ctx.repo, &session)?;
    if !ctx.opts.quiet {
        render::note(report.explain().trim_end());
    }

    let plan = match &args.plan {
        Some(path) => load_plan_file(path)?,
        None => ctx.load_session_plan(&session)?,
    };
    ctx.append(
        &session,
        EventKind::Resume,
        json!({
            "events": report.events,
            "last_seq": report.last_seq,
            "truncated_bytes": report.truncated_bytes,
            "rolled_back": report.rolled_back,
            "completed": report.progress.completed_count(),
        }),
    );

    let plan = confirm_plan(&ctx, &session, plan, "")?;
    if args.dry_run {
        render::print_plan(&plan);
        render::note("--dry-run：只展示步骤，不执行。");
        return Ok(exit::OK);
    }

    let mut agent = ctx
        .agent()
        .with_approver(ctx.approver())
        .with_checkpoint_required(!args.allow_non_git)
        .with_command_timeout(ctx.settings.command_timeout_s);
    if !args.allow_non_git && !ctx.repo.join(".git").exists() {
        return Err(LoomError::Config(
            "不是 git 仓库：写步骤无法创建检查点（--allow-non-git 可显式放宽）".into(),
        ));
    }

    let mut progress = report.progress;
    execute(&ctx, &mut agent, &session, &plan, &mut progress).await
}

async fn execute(
    ctx: &Ctx,
    agent: &mut loom_agent::Agent,
    session: &SessionId,
    plan: &Plan,
    progress: &mut SessionProgress,
) -> LoomResult<i32> {
    let cancel = CancellationToken::new();
    let watcher = cancel.clone();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            watcher.cancel();
        }
    });

    render::heading(&format!("开始执行 {}（{} 步）", plan.id, plan.steps.len()));
    let report = agent.run_plan(session, plan, progress, cancel.clone()).await;

    let result = match report {
        Ok(r) => r,
        Err(e) => {
            ctx.append(session, EventKind::Interrupt, json!({ "error": e.to_string() }));
            let status = if matches!(e, LoomError::Interrupted(_)) { "interrupted" } else { "failed" };
            ctx.end_session(session, status);
            if let Ok(events) = ctx.db.load_events(session) {
                let _ = ctx.mirror_events(session, &events);
            }
            return Err(e);
        }
    };

    for outcome in &result.outcomes {
        let mark = if outcome.status.is_success() { "✓" } else { "✗" };
        println!(
            "  {mark} {} [{}] {:.2} CU{}",
            outcome.goal,
            outcome.status.as_str(),
            outcome.cu,
            if outcome.changed.is_empty() {
                String::new()
            } else {
                format!(" · 改动 {}", outcome.changed.join(", "))
            }
        );
        if let Some(msg) = &outcome.message {
            for line in msg.lines().take(6) {
                println!("      {line}");
            }
        }
        if let Some(cp) = &outcome.checkpoint {
            println!("      检查点 {cp}（`loom resume` 可从最近进度继续）");
        }
    }

    let body = render_run_report(plan, &result);
    let _ = ctx.write_session_report(session, &body);
    if let Ok(events) = ctx.db.load_events(session) {
        let _ = ctx.mirror_events(session, &events);
    }

    let code = exit_code_for(result.failed());
    let status = if code == exit::OK {
        "done"
    } else if code == exit::INTERRUPTED {
        "interrupted"
    } else {
        "failed"
    };
    ctx.end_session(session, status);

    render::note(&format!(
        "合计 {:.2} CU，{} 步完成，{} 步未成功",
        result.spent_cu,
        result.completed(),
        result.outcomes.len() - result.completed()
    ));
    Ok(code)
}

fn render_run_report(plan: &Plan, report: &loom_agent::session::RunReport) -> String {
    let mut out = String::new();
    out.push_str(&format!("# 执行报告 {}\n\n任务：{}\n\n", plan.id, plan.task));
    for (i, o) in report.outcomes.iter().enumerate() {
        out.push_str(&format!(
            "{}. [{}] {} · {:.2} CU · {} ms\n",
            i + 1,
            o.status.as_str(),
            o.goal,
            o.cu,
            o.duration_ms
        ));
        if !o.changed.is_empty() {
            out.push_str(&format!("   改动：{}\n", o.changed.join(", ")));
        }
        if let Some(cp) = &o.checkpoint {
            out.push_str(&format!("   检查点：{cp}\n"));
        }
        if let Some(m) = &o.message {
            out.push_str(&format!("   说明：{m}\n"));
        }
    }
    out.push_str(&format!("\n合计 {:.2} CU\n", report.spent_cu));
    out
}

fn confirm_plan(ctx: &Ctx, session: &SessionId, mut plan: Plan, task: &str) -> LoomResult<Plan> {
    if plan.task.trim().is_empty() && !task.is_empty() {
        plan.task = task.to_string();
    }
    render::print_plan(&plan);

    if plan.confirmed {
        return Ok(plan);
    }
    if ctx.opts.yes {
        plan.confirmed = true;
        plan.confirmed_by = Some("cli --yes".into());
        return Ok(plan);
    }
    if !render::confirm("执行这份计划吗？") {
        return Err(LoomError::Rejected(
            "计划未确认，不执行；确认后可 `loom run --plan <文件>`".into(),
        ));
    }
    plan.confirmed = true;
    plan.confirmed_by = Some("user".into());
    ctx.append(
        session,
        EventKind::PlanCreated,
        json!({
            "plan_id": plan.id.as_str(),
            "task": plan.task,
            "steps": plan.steps.len(),
            "estimated_cu": plan.estimated_cu,
            "confirmed": true,
        }),
    );
    Ok(plan)
}

fn save_plan(ctx: &Ctx, session: &SessionId, plan: &Plan, out: Option<&Path>) -> LoomResult<std::path::PathBuf> {
    let path = match out {
        Some(p) if p.is_absolute() => p.to_path_buf(),
        Some(p) => ctx.repo.join(p),
        None => {
            let dir = ctx.repo.join(".loom/plans");
            std::fs::create_dir_all(&dir)?;
            dir.join(format!("{}.json", plan.id))
        }
    };
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    loom_core::util::atomic_write(&path, serde_json::to_vec_pretty(plan)?.as_slice())?;
    let _ = ctx.save_plan(session, plan)?;
    Ok(path)
}

fn load_plan_file(path: &Path) -> LoomResult<Plan> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        LoomError::NotFound(format!("计划文件 {} 无法读取：{e}", path.display()))
    })?;
    let plan: Plan = serde_json::from_str(&text)
        .map_err(|e| LoomError::Config(format!("计划文件 {} 不是合法 JSON：{e}", path.display())))?;
    plan.validate()
        .map_err(|e| LoomError::Config(format!("计划不可执行：{e}")))?;
    Ok(plan)
}

// ---------------------------------------------------------------- sessions

pub fn sessions_list(ctx: Ctx, all: bool) -> LoomResult<i32> {
    let repo = if all {
        None
    } else {
        Some(ctx.repo.display().to_string())
    };
    let mut rows = ctx.db.list_sessions(repo.as_deref())?;
    rows.sort_by(|a, b| b.started_at.cmp(&a.started_at));

    if ctx.opts.json {
        println!("{}", serde_json::to_string_pretty(&rows)?);
        return Ok(exit::OK);
    }
    if rows.is_empty() {
        render::note("没有会话。`loom ask \"…\"` 会创建一个。");
        return Ok(exit::OK);
    }
    for row in rows {
        let name = row.name.clone().unwrap_or_else(|| "-".into());
        let spent = ctx.db.usage_total_cu(&row.id).unwrap_or(0.0);
        println!(
            "{}  {:<9} {:<10} {:>7.2} CU  {}",
            render::short(row.id.as_str(), 14),
            row.status,
            row.started_at.get(..16).unwrap_or(&row.started_at),
            spent,
            render::short(&name, 48)
        );
    }
    Ok(exit::OK)
}

pub fn sessions_show(ctx: Ctx, id: &str, events: usize) -> LoomResult<i32> {
    let session = SessionId::from_raw(id.to_string());
    let row = ctx.db.get_session(&session)?.ok_or_else(|| {
        LoomError::NotFound(format!("会话 {id} 不存在；用 `loom sessions` 查看"))
    })?;
    if ctx.opts.json {
        println!("{}", serde_json::to_string_pretty(&row)?);
        return Ok(exit::OK);
    }
    println!("会话 {}", row.id);
    render::kv("仓库", &row.repo_path);
    render::kv("模型", &row.model);
    render::kv("信任", &row.trust_level);
    render::kv("状态", &row.status);
    render::kv("预算", format!("{:.2} CU", row.budget));
    render::kv(
        "已用",
        format!("{:.2} CU", ctx.db.usage_total_cu(&session).unwrap_or(0.0)),
    );
    render::kv("开始", &row.started_at);
    if let Some(end) = &row.ended_at {
        render::kv("结束", end);
    }
    if let Some(name) = &row.name {
        render::kv("任务", name);
    }

    let all = ctx.db.load_events(&session)?;
    println!("\n事件（共 {}，显示最近 {}）", all.len(), events.min(all.len()));
    for e in all.iter().rev().take(events).collect::<Vec<_>>().into_iter().rev() {
        let brief = render::short(&e.payload.to_string(), 100);
        println!("  #{:<5} {}  {}", e.seq, e.kind.as_str(), brief);
    }
    Ok(exit::OK)
}

pub fn sessions_delete(ctx: Ctx, id: &str) -> LoomResult<i32> {
    let session = SessionId::from_raw(id.to_string());
    if ctx.db.get_session(&session)?.is_none() {
        return Err(LoomError::NotFound(format!("会话 {id} 不存在")));
    }
    if !ctx.opts.yes && !render::confirm(&format!("删除会话 {id} 及其事件轨迹？")) {
        return Err(LoomError::Rejected("用户取消删除".into()));
    }
    ctx.db.delete_session(&session)?;
    let dir = ctx.session_dir(&session);
    if dir.exists() {
        std::fs::remove_dir_all(dir)?;
    }
    render::note(&format!("已删除会话 {id}"));
    Ok(exit::OK)
}

pub fn sessions_rename(ctx: Ctx, id: &str, name: &str) -> LoomResult<i32> {
    let session = SessionId::from_raw(id.to_string());
    ctx.db.rename_session(&session, name)?;
    render::note(&format!("会话 {id} 已重命名为 {}", render::short(name, 60)));
    Ok(exit::OK)
}

/// Shared with `loom cost` when no session is given.
pub fn latest_session(ctx: &Ctx) -> Option<SessionId> {
    ctx.db
        .list_sessions(Some(&ctx.repo.display().to_string()))
        .ok()
        .and_then(|rows| {
            rows.into_iter()
                .max_by(|a, b| a.started_at.cmp(&b.started_at))
                .map(|r| r.id)
        })
}
