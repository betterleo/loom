//! `loom memory list|add|forget|purge` (FR-21..FR-24).

use chrono::Utc;
use loom_core::ids::MemoryId;
use loom_core::memory::{MemoryEntry, MemoryScope};
use loom_core::{exit, LoomError, LoomResult};

use crate::cli::{MemoryArgs, MemoryCmd};
use crate::ctx::Ctx;
use crate::render;

pub fn run(ctx: Ctx, args: MemoryArgs) -> LoomResult<i32> {
    match args.cmd {
        MemoryCmd::List { scope, all_repos } => list(&ctx, scope.as_deref(), all_repos),
        MemoryCmd::Add { content, scope, tags } => add(&ctx, &content.join(" "), &scope, tags),
        MemoryCmd::Forget { id } => forget(&ctx, &id),
        MemoryCmd::Purge { scope, force } => purge(&ctx, &scope, force),
    }
}

fn list(ctx: &Ctx, scope: Option<&str>, all_repos: bool) -> LoomResult<i32> {
    let scope = match scope {
        Some(s) => Some(MemoryScope::parse(s).ok_or_else(|| {
            LoomError::Config(format!("未知作用域 {s}；可用 work、project、user"))
        })?),
        None => None,
    };
    let repo = if all_repos {
        None
    } else {
        Some(ctx.repo.display().to_string())
    };
    let mut entries = ctx.db.memory_list(scope, repo.as_deref())?;
    entries.sort_by(|a, b| b.decay.partial_cmp(&a.decay).unwrap_or(std::cmp::Ordering::Equal));

    if ctx.opts.json {
        println!("{}", serde_json::to_string_pretty(&entries)?);
        return Ok(exit::OK);
    }
    if entries.is_empty() {
        render::note("没有记忆。`loom memory add \"…\"` 写入一条。");
        return Ok(exit::OK);
    }
    let now = Utc::now();
    for m in &entries {
        let decay = m.compute_decay(now);
        println!(
            "{}  {:<8} {:.2}  {}",
            render::short(m.id.as_str(), 12),
            m.scope.as_str(),
            decay,
            render::short(&m.content, 100)
        );
        if !m.tags.is_empty() {
            println!("    tag: {}", m.tags.join(", "));
        }
    }
    render::note(&format!("共 {} 条", entries.len()));
    Ok(exit::OK)
}

fn add(ctx: &Ctx, content: &str, scope: &str, tags: Vec<String>) -> LoomResult<i32> {
    let content = content.trim();
    if content.is_empty() {
        return Err(LoomError::Rejected("记忆内容为空".into()));
    }
    let scope = MemoryScope::parse(scope)
        .ok_or_else(|| LoomError::Config(format!("未知作用域 {scope}；可用 work、project、user")))?;
    let now = Utc::now();
    let entry = MemoryEntry {
        id: MemoryId::new(),
        scope,
        repo: if scope == MemoryScope::User {
            String::new()
        } else {
            ctx.repo.display().to_string()
        },
        content: content.to_string(),
        tags,
        source: "cli".into(),
        confidence: 0.8,
        created_at: now,
        last_hit: None,
        decay: 0.0,
        negative: false,
    };
    let decay = entry.compute_decay(now);
    let mut entry = entry;
    entry.decay = decay;
    ctx.db.memory_insert(&entry)?;
    // Trace whatever the write touched, but never invent a session: an event
    // with no session owner would be unattributable in the audit log.
    if let Some(session) = crate::cmds::session::latest_session(ctx) {
        ctx.append(
            &session,
            loom_core::event::EventKind::MemoryWrite,
            serde_json::json!({
                "id": entry.id.as_str(),
                "scope": entry.scope.as_str(),
                "content": entry.content,
                "source": entry.source,
            }),
        );
    }
    render::note(&format!("已写入记忆 {}", entry.id));
    Ok(exit::OK)
}

fn forget(ctx: &Ctx, id: &str) -> LoomResult<i32> {
    let id = MemoryId::from_raw(id.to_string());
    if ctx.db.memory_delete(&id)? {
        render::note(&format!("已删除记忆 {id}"));
    } else {
        return Err(LoomError::NotFound(format!(
            "记忆 {id} 不存在；用 `loom memory list` 查看"
        )));
    }
    Ok(exit::OK)
}

fn purge(ctx: &Ctx, scope: &str, force: bool) -> LoomResult<i32> {
    let scope = MemoryScope::parse(scope)
        .ok_or_else(|| LoomError::Config(format!("未知作用域 {scope}")))?;
    let repo = ctx.repo.display().to_string();
    let target = if scope == MemoryScope::User { None } else { Some(repo.as_str()) };
    let count = ctx.db.memory_count(Some(scope), target)?;
    if count == 0 {
        render::note("该作用域没有记忆");
        return Ok(exit::OK);
    }
    if !force && !(ctx.opts.yes || render::confirm(&format!("清空 {} 作用域的 {count} 条记忆？", scope.as_str()))) {
        return Err(LoomError::Rejected("用户取消清空".into()));
    }
    let n = ctx.db.memory_purge(Some(scope), target)?;
    render::note(&format!("已清除 {n} 条记忆"));
    Ok(exit::OK)
}
