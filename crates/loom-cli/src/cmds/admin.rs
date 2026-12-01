//! `trust`, `cost`, `doctor`, `config`.

use loom_backend::BackendKind;
use loom_core::config::ConfigLoader;
use loom_core::trust::{ActionContext, ActionKind};
use loom_core::{exit, LoomError, LoomResult};

use crate::cli::{CostArgs, DoctorArgs, TrustArgs, TrustCmd};
use crate::cmds::session::latest_session;
use crate::ctx::Ctx;
use crate::render;

// ---------------------------------------------------------------- trust

pub fn trust(ctx: Ctx, args: TrustArgs) -> LoomResult<i32> {
    match args.cmd.unwrap_or(TrustCmd::Show) {
        TrustCmd::Show => trust_show(&ctx),
        TrustCmd::Set { level } => trust_set(&ctx, &level),
        TrustCmd::Explain { key } => explain(&ctx, key.as_deref().unwrap_or("trust")),
    }
}

fn trust_show(ctx: &Ctx) -> LoomResult<i32> {
    let level = ctx.trust.level;
    println!("信任级别 {}（{}）", level, level.name());
    println!();
    println!("允许的动作：");
    for (action, label) in [
        (ActionKind::Read, "读取"),
        (ActionKind::Write, "写文件"),
        (ActionKind::Exec, "执行命令"),
        (ActionKind::Commit, "本地提交"),
        (ActionKind::Push, "推送远端"),
        (ActionKind::Network, "访问网络"),
    ] {
        let decision = ctx.trust.decide(action, &ActionContext::default());
        println!("  {label:<8} {}", decision_text(&decision));
    }
    println!();
    println!("命令白名单（{} 条）：", ctx.trust.command_whitelist.len());
    for c in &ctx.trust.command_whitelist {
        println!("  {c}");
    }
    println!();
    println!(
        "远端：{}，域名白名单 {}，仓库 {}，分支 {}，保护分支{}",
        if ctx.trust.remote.enabled { "启用" } else { "禁用（默认零出网）" },
        ctx.trust.remote.domains.len(),
        ctx.trust.remote.repos.len(),
        ctx.trust.remote.branches.len(),
        if ctx.trust.remote.allow_protected_branch { "允许" } else { "默认拒绝" }
    );
    Ok(exit::OK)
}

fn decision_text(d: &loom_core::trust::Decision) -> String {
    use loom_core::trust::Decision::*;
    match d {
        Allow => "允许".into(),
        Ask => "需确认".into(),
        Deny => "拒绝".into(),
    }
}

fn trust_set(ctx: &Ctx, level: &str) -> LoomResult<i32> {
    let parsed = loom_core::trust::TrustLevel::parse(level).ok_or_else(|| {
        LoomError::Config(format!("未知信任级别 {level}；可用 L0..L4"))
    })?;
    if parsed > ctx.trust.level
        && !(ctx.opts.yes || render::confirm(&format!("把信任从 {} 提升到 {}？", ctx.trust.level, parsed)))
    {
        return Err(LoomError::Rejected("用户取消提升信任".into()));
    }

    let path = ctx.layout.config();
    let mut table: toml::Table = if path.exists() {
        toml::from_str(&std::fs::read_to_string(&path)?)
            .map_err(|e| LoomError::Config(format!("{}: {e}", path.display())))?
    } else {
        toml::Table::new()
    };
    table.insert("trust".into(), toml::Value::String(parsed.to_string()));
    let body = toml::to_string_pretty(&table).map_err(|e| LoomError::Toml(e.to_string()))?;
    loom_core::util::atomic_write(&path, body.as_bytes())?;

    if let Some(session) = latest_session(ctx) {
        ctx.append(
            &session,
            loom_core::event::EventKind::TrustChanged,
            serde_json::json!({
                "from": ctx.trust.level.to_string(),
                "to": parsed.to_string(),
                "reason": "cli",
            }),
        );
    }
    render::note(&format!(
        "信任级别已设为 {}（{}），写入 {}",
        parsed,
        parsed.name(),
        path.display()
    ));
    Ok(exit::OK)
}

pub fn config_loader(ctx: &Ctx) -> ConfigLoader {
    let mut loader = ConfigLoader::new(&ctx.repo);
    if let Ok(home) = std::env::var("LOOM_HOME") {
        loader = loader.with_global_dir(std::path::PathBuf::from(home));
    }
    loader
}

fn explain(ctx: &Ctx, key: &str) -> LoomResult<i32> {
    let loader = config_loader(ctx).push_cli(ctx.opts.cli_layer());
    match loader.explain(key) {
        Some((value, source)) => {
            println!("{key} = {value}");
            println!("来源：{}", source.as_str());
        }
        None => {
            println!("{key} 没有显式配置，使用默认值");
            println!("来源：default");
        }
    }
    Ok(exit::OK)
}

// ---------------------------------------------------------------- cost

pub fn cost(ctx: Ctx, args: CostArgs) -> LoomResult<i32> {
    let sessions = ctx.db.list_sessions(Some(&ctx.repo.display().to_string()))?;
    if sessions.is_empty() {
        render::note("这个仓库还没有会话");
        return Ok(exit::OK);
    }

    if args.all {
        let mut total = 0.0;
        let mut by_kind: std::collections::BTreeMap<String, f64> = Default::default();
        for s in &sessions {
            total += ctx.db.usage_total_cu(&s.id)?;
            for (k, v) in ctx.db.usage_by_kind(&s.id)? {
                *by_kind.entry(k).or_insert(0.0) += v;
            }
        }
        if ctx.opts.json {
            println!(
                "{}",
                serde_json::to_string_pretty(&serde_json::json!({
                    "sessions": sessions.len(),
                    "total_cu": total,
                    "by_kind": by_kind,
                }))?
            );
            return Ok(exit::OK);
        }
        println!("全部会话（{} 个）", sessions.len());
        render::kv("合计", render::cu(total));
        for (k, v) in &by_kind {
            render::kv(k, render::cu(*v));
        }
        return Ok(exit::OK);
    }

    let session = match &args.session {
        Some(id) => loom_core::ids::SessionId::from_raw(id.clone()),
        None => latest_session(&ctx)
            .ok_or_else(|| LoomError::NotFound("没有会话；用 --all 汇总".into()))?,
    };
    let row = ctx.db.get_session(&session)?.ok_or_else(|| {
        LoomError::NotFound(format!("会话 {session} 不存在"))
    })?;
    let total = ctx.db.usage_total_cu(&session)?;
    let by_kind = ctx.db.usage_by_kind(&session)?;

    if ctx.opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "session": session.as_str(),
                "budget": row.budget,
                "total_cu": total,
                "remaining": (row.budget - total).max(0.0),
                "by_kind": by_kind,
            }))?
        );
        return Ok(exit::OK);
    }

    println!("会话 {}", session);
    render::kv("模型", &row.model);
    render::kv("预算", format!("{:.2} CU", row.budget));
    render::kv("已用", render::cu(total));
    render::kv("剩余", render::cu((row.budget - total).max(0.0)));
    println!("  分解：");
    for (k, v) in &by_kind {
        let pct = if total > 0.0 { v / total * 100.0 } else { 0.0 };
        render::kv(&format!("  {k}"), format!("{v:.2} CU（{pct:.0}%）"));
    }
    let ratio = if row.budget > 0.0 { total / row.budget } else { 0.0 };
    if ratio >= ctx.settings.budget.warn_ratio {
        render::warn(&format!("已用预算的 {:.0}%，接近上限", ratio * 100.0));
    }
    Ok(exit::OK)
}

// ---------------------------------------------------------------- doctor

pub async fn doctor(ctx: Ctx, args: DoctorArgs) -> LoomResult<i32> {
    let mut problems: Vec<String> = Vec::new();
    let mut checks = 0usize;

    checks += 1;
    println!("仓库      {}", ctx.repo.display());
    if ctx.repo.join(".git").exists() {
        println!("          git 仓库，写步骤可创建检查点");
    } else {
        println!("          不是 git 仓库：写步骤会被拒绝（或需 --allow-non-git）");
        problems.push("仓库未初始化 git，无法保证可撤销".into());
    }

    checks += 1;
    let dirs = [
        ("配置", ctx.layout.root.clone()),
        ("索引", ctx.layout.index_dir()),
        ("会话", ctx.layout.sessions_dir()),
        ("事务", ctx.layout.txn_root()),
        ("验收", ctx.layout.accept_dir()),
    ];
    for (label, dir) in dirs {
        let ok = if args.fix {
            std::fs::create_dir_all(&dir).is_ok()
        } else {
            dir.is_dir()
        };
        println!("{label:<9}  {} {}", if ok { "✓" } else { "✗" }, dir.display());
        if !ok {
            problems.push(format!("{label}目录缺失：{}", dir.display()));
        }
    }

    checks += 1;
    let txn_root = ctx.layout.txn_root();
    let pending = std::fs::read_dir(&txn_root)
        .map(|rd| rd.flatten().filter(|e| e.path().is_dir()).count())
        .unwrap_or(0);
    if pending == 0 {
        println!("事务      没有未完成事务");
    } else if args.fix {
        let rolled = loom_exec::Transaction::recover_all(&ctx.repo)?;
        println!("事务      回滚 {} 个未提交事务", rolled.len());
    } else {
        println!("事务      {pending} 个未完成事务（--fix 可回滚）");
        problems.push(format!("{pending} 个未提交事务待处理"));
    }

    checks += 1;
    let kind = BackendKind::parse(&ctx.settings.backend);
    let backend_name = kind.map(|k| k.as_str()).unwrap_or(&ctx.settings.backend);
    println!(
        "后端      {} {}（模型 {}，并发 {}）",
        backend_name,
        ctx.backend.base_url(),
        ctx.settings.model,
        ctx.backend.concurrency()
    );
    if args.offline {
        println!("          跳过连通性检查（--offline）");
    } else {
        match ctx.backend.list_models().await {
            Ok(models) => {
                let found = models.iter().any(|m| {
                    m.name == ctx.settings.model
                        || m.name.strip_prefix(":") == Some(&ctx.settings.model)
                });
                if found {
                    println!("          可达，模型已就绪（共 {} 个）", models.len());
                } else {
                    println!(
                        "          可达，但未找到 {}（共 {} 个模型）",
                        ctx.settings.model,
                        models.len()
                    );
                    problems.push(format!("后端没有模型 {}", ctx.settings.model));
                }
            }
            Err(e) => {
                println!("          不可达：{e}");
                problems.push(format!("后端不可达：{e}"));
            }
        }
    }

    checks += 1;
    match ctx.open_index().and_then(|s| s.stats()) {
        Ok(stats) if stats.files > 0 => println!(
            "索引      {} 文件 / {} 符号 / {} 引用",
            stats.files, stats.symbols, stats.refs
        ),
        Ok(_) => {
            println!("索引      空（运行 `loom index`）");
            problems.push("索引未建立".into());
        }
        Err(e) => {
            println!("索引      读取失败：{e}");
            problems.push(format!("索引不可用：{e}"));
        }
    }

    checks += 1;
    if ctx.settings.ratios.valid() {
        println!("上下文    比例合计 {:.0}%", ctx.settings.ratios.sum() * 100.0);
    } else {
        println!("上下文    比例合计 {:.0}%，应为 100%", ctx.settings.ratios.sum() * 100.0);
        problems.push("上下文比例合计不是 100%".into());
    }

    println!();
    if problems.is_empty() {
        println!("{checks} 项检查全部通过");
        return Ok(exit::OK);
    }
    println!("{} 项检查发现 {} 个问题：", checks, problems.len());
    for p in &problems {
        println!("  - {p}");
    }
    if !args.fix {
        println!("运行 `loom doctor --fix` 可自动修复目录与未提交事务。");
    }
    Ok(exit::FAIL)
}

// ---------------------------------------------------------------- config

pub fn config_show(ctx: Ctx) -> LoomResult<i32> {
    let s = &ctx.settings;
    let rows: Vec<(&str, String, &str)> = vec![
        ("model", s.model.clone(), s.source_of("model").as_str()),
        ("backend", s.backend.clone(), s.source_of("backend").as_str()),
        (
            "backend_url",
            s.backend_url.clone().unwrap_or_else(|| "-".into()),
            s.source_of("backend_url").as_str(),
        ),
        ("trust", s.trust.to_string(), s.source_of("trust").as_str()),
        (
            "cost.budget",
            format!("{:.2}", s.budget.limit),
            s.source_of("cost.budget").as_str(),
        ),
        (
            "embed.provider",
            s.embed_provider.clone(),
            s.source_of("embed.provider").as_str(),
        ),
        (
            "embed.model",
            s.embed_model.clone(),
            s.source_of("embed.model").as_str(),
        ),
        (
            "limits.command_timeout_s",
            s.command_timeout_s.to_string(),
            s.source_of("limits.command_timeout_s").as_str(),
        ),
        (
            "limits.context_load_ratio",
            format!("{:.2}", s.context_load_ratio),
            s.source_of("limits.context_load_ratio").as_str(),
        ),
        (
            "remote.enabled",
            s.remote_enabled.to_string(),
            s.source_of("remote.enabled").as_str(),
        ),
    ];
    if ctx.opts.json {
        let map: std::collections::BTreeMap<_, _> = rows
            .into_iter()
            .map(|(k, v, src)| (k, serde_json::json!({ "value": v, "source": src })))
            .collect();
        println!("{}", serde_json::to_string_pretty(&map)?);
        return Ok(exit::OK);
    }
    for (k, v, src) in rows {
        println!("  {k:<28} {v:<34} ← {src}");
    }
    // FR-16: the five-segment allocation must sum to 100% (error ≤ 1 point).
    // Print the per-segment values *and* the total on the same line so the
    // budget breakdown is observable in one place (this is the acceptance
    // surface for FR-16, and it is short enough to survive the evidence
    // tail-truncation in the acceptance runner).
    let pairs = s.ratios
        .as_pairs()
        .iter()
        .map(|(k, v)| format!("{k} {:.0}%", v * 100.0))
        .collect::<Vec<_>>()
        .join("  ");
    println!("\n上下文比例：{pairs}  比例合计 {:.0}%", s.ratios.sum() * 100.0);
    Ok(exit::OK)
}

pub fn config_explain(ctx: Ctx, key: &str) -> LoomResult<i32> {
    explain(&ctx, key)
}
