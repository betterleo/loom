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
    let actions = [
        (ActionKind::Read, "read", "读取"),
        (ActionKind::Write, "write", "写文件"),
        (ActionKind::Exec, "exec", "执行命令"),
        (ActionKind::Commit, "commit", "本地提交"),
        (ActionKind::Push, "push", "推送远端"),
        (ActionKind::Network, "network", "访问网络"),
    ];

    if ctx.opts.json {
        let mut decisions = serde_json::Map::new();
        for (action, key, _) in actions {
            let decision = ctx.trust.decide(action, &ActionContext::default());
            decisions.insert(key.into(), decision_code(&decision).into());
        }
        println!(
            "{}",
            serde_json::to_string_pretty(&serde_json::json!({
                "level": level.to_string(),
                "name": level.name(),
                "actions": decisions,
                "command_whitelist": ctx.trust.command_whitelist,
                "remote": {
                    "enabled": ctx.trust.remote.enabled,
                    "domains": ctx.trust.remote.domains,
                    "repos": ctx.trust.remote.repos,
                    "branches": ctx.trust.remote.branches,
                    "allow_protected_branch": ctx.trust.remote.allow_protected_branch,
                },
            }))?
        );
        return Ok(exit::OK);
    }

    println!("信任级别 {}（{}）", level, level.name());
    println!();
    println!("允许的动作：");
    for (action, _, label) in actions {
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

fn decision_code(d: &loom_core::trust::Decision) -> &'static str {
    use loom_core::trust::Decision::*;
    match d {
        Allow => "allow",
        Ask => "ask",
        Deny => "deny",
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
    // Keep the shape identical to `cost --all`: an object keyed by kind.
    let by_kind: std::collections::BTreeMap<String, f64> =
        ctx.db.usage_by_kind(&session)?.into_iter().collect();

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

#[derive(serde::Serialize)]
struct DirCheck {
    path: String,
    ok: bool,
}

#[derive(serde::Serialize, Default)]
struct BackendCheck {
    kind: String,
    url: String,
    model: String,
    concurrency: usize,
    offline: bool,
    reachable: Option<bool>,
    model_found: Option<bool>,
    model_count: usize,
    error: Option<String>,
}

#[derive(serde::Serialize)]
struct IndexCheck {
    files: usize,
    symbols: usize,
    refs: usize,
    bytes: u64,
}

#[derive(serde::Serialize)]
struct DoctorReport {
    repo: String,
    git: bool,
    dirs: std::collections::BTreeMap<String, DirCheck>,
    pending_transactions: usize,
    transactions_rolled_back: usize,
    backend: BackendCheck,
    index: Option<IndexCheck>,
    context_ratio: f64,
    context_ratio_valid: bool,
    checks: usize,
    problems: Vec<String>,
    ok: bool,
}

pub async fn doctor(ctx: Ctx, args: DoctorArgs) -> LoomResult<i32> {
    let json = ctx.opts.json;
    let mut problems: Vec<String> = Vec::new();
    let mut checks = 0usize;
    let mut dirs: std::collections::BTreeMap<String, DirCheck> = Default::default();
    let mut backend = BackendCheck::default();
    let mut index = None;
    let mut rolled_back = 0usize;

    checks += 1;
    let git = ctx.repo.join(".git").exists();
    if !json {
        println!("仓库      {}", ctx.repo.display());
        if git {
            println!("          git 仓库，写步骤可创建检查点");
        } else {
            println!("          不是 git 仓库：写步骤会被拒绝（或需 --allow-non-git）");
        }
    }
    if !git {
        problems.push("仓库未初始化 git，无法保证可撤销".into());
    }

    checks += 1;
    let dir_checks = [
        ("config", "配置", ctx.layout.root.clone()),
        ("index", "索引", ctx.layout.index_dir()),
        ("sessions", "会话", ctx.layout.sessions_dir()),
        ("txn", "事务", ctx.layout.txn_root()),
        ("accept", "验收", ctx.layout.accept_dir()),
    ];
    for (key, label, dir) in dir_checks {
        let ok = if args.fix {
            std::fs::create_dir_all(&dir).is_ok()
        } else {
            dir.is_dir()
        };
        dirs.insert(
            key.into(),
            DirCheck { path: dir.display().to_string(), ok },
        );
        if !json {
            println!("{label:<9}  {} {}", if ok { "✓" } else { "✗" }, dir.display());
        }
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
        if !json {
            println!("事务      没有未完成事务");
        }
    } else if args.fix {
        let rolled = loom_exec::Transaction::recover_all(&ctx.repo)?;
        rolled_back = rolled.len();
        if !json {
            println!("事务      回滚 {} 个未提交事务", rolled.len());
        }
    } else {
        if !json {
            println!("事务      {pending} 个未完成事务（--fix 可回滚）");
        }
        problems.push(format!("{pending} 个未提交事务待处理"));
    }

    checks += 1;
    let kind = BackendKind::parse(&ctx.settings.backend);
    let backend_name = kind.map(|k| k.as_str()).unwrap_or(&ctx.settings.backend);
    backend.kind = backend_name.to_string();
    backend.url = ctx.backend.base_url().to_string();
    backend.model = ctx.settings.model.clone();
    backend.concurrency = ctx.backend.concurrency();
    backend.offline = args.offline;
    if !json {
        println!(
            "后端      {} {}（模型 {}，并发 {}）",
            backend_name,
            ctx.backend.base_url(),
            ctx.settings.model,
            ctx.backend.concurrency()
        );
    }
    if args.offline {
        if !json {
            println!("          跳过连通性检查（--offline）");
        }
    } else {
        match ctx.backend.list_models().await {
            Ok(models) => {
                let found = models.iter().any(|m| {
                    m.name == ctx.settings.model
                        || m.name.strip_prefix(":") == Some(&ctx.settings.model)
                });
                backend.reachable = Some(true);
                backend.model_found = Some(found);
                backend.model_count = models.len();
                if !json {
                    if found {
                        println!("          可达，模型已就绪（共 {} 个）", models.len());
                    } else {
                        println!(
                            "          可达，但未找到 {}（共 {} 个模型）",
                            ctx.settings.model,
                            models.len()
                        );
                    }
                }
                if !found {
                    problems.push(format!("后端没有模型 {}", ctx.settings.model));
                }
            }
            Err(e) => {
                backend.reachable = Some(false);
                backend.model_found = Some(false);
                backend.error = Some(e.to_string());
                if !json {
                    println!("          不可达：{e}");
                }
                problems.push(format!("后端不可达：{e}"));
            }
        }
    }

    checks += 1;
    match ctx.open_index().and_then(|s| s.stats()) {
        Ok(stats) if stats.files > 0 => {
            if !json {
                println!(
                    "索引      {} 文件 / {} 符号 / {} 引用",
                    stats.files, stats.symbols, stats.refs
                );
            }
            index = Some(IndexCheck {
                files: stats.files,
                symbols: stats.symbols,
                refs: stats.refs,
                bytes: stats.bytes,
            });
        }
        Ok(_) => {
            if !json {
                println!("索引      空（运行 `loom index`）");
            }
            problems.push("索引未建立".into());
        }
        Err(e) => {
            if !json {
                println!("索引      读取失败：{e}");
            }
            problems.push(format!("索引不可用：{e}"));
        }
    }

    checks += 1;
    let ratio = ctx.settings.ratios.sum();
    let ratio_valid = ctx.settings.ratios.valid();
    if !json {
        if ratio_valid {
            println!("上下文    比例合计 {:.0}%", ratio * 100.0);
        } else {
            println!("上下文    比例合计 {:.0}%，应为 100%", ratio * 100.0);
        }
    }
    if !ratio_valid {
        problems.push("上下文比例合计不是 100%".into());
    }

    let ok = problems.is_empty();
    if json {
        let report = DoctorReport {
            repo: ctx.repo.display().to_string(),
            git,
            dirs,
            pending_transactions: pending,
            transactions_rolled_back: rolled_back,
            backend,
            index,
            context_ratio: ratio,
            context_ratio_valid: ratio_valid,
            checks,
            problems,
            ok,
        };
        println!("{}", serde_json::to_string_pretty(&report)?);
        return Ok(if ok { exit::OK } else { exit::FAIL });
    }

    println!();
    if ok {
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
