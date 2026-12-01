//! `loom index` and `loom search`.

use loom_context::{retrieve, IndexOptions, Indexer};
use loom_core::{exit, LoomError, LoomResult};
use serde_json::json;

use crate::cli::{IndexArgs, SearchArgs};
use crate::ctx::{ChannelEmbedder, Ctx};

pub async fn index(ctx: Ctx, args: IndexArgs) -> LoomResult<i32> {
    let store = ctx.open_index()?;
    if args.full {
        store.clear()?;
        render::note("已清空索引，开始全量重建");
    }

    let opts = IndexOptions {
        max_file_kb: ctx.settings.index_max_file_kb,
        extra_excludes: ctx.settings.index_exclude.clone(),
        only_languages: ctx.settings.index_languages.clone(),
        max_files: 200_000,
    };

    let started = std::time::Instant::now();
    let indexer = Indexer::new(&store, ctx.repo.clone());
    let progress = indexer.index_all(&opts)?;
    let stats = store.stats()?;

    if ctx.opts.json {
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "progress": {
                    "scanned": progress.scanned,
                    "indexed": progress.indexed,
                    "unchanged": progress.unchanged,
                    "removed": progress.removed,
                    "binary_skipped": progress.binary_skipped,
                    "too_large": progress.too_large,
                    "errors": progress.errors,
                    "bytes": progress.bytes,
                    "elapsed_ms": progress.elapsed_ms,
                },
                "stats": {
                    "files": stats.files,
                    "symbols": stats.symbols,
                    "refs": stats.refs,
                    "languages": stats.languages,
                }
            }))?
        );
    } else if args.stats {
        print_stats(&stats);
    } else {
        println!("{}", progress.summary());
        print_stats(&stats);
        println!("用时 {:.2}s", started.elapsed().as_secs_f64());
    }
    Ok(exit::OK)
}

fn print_stats(stats: &loom_context::IndexStats) {
    render::kv("文件", stats.files);
    render::kv("符号", stats.symbols);
    render::kv("引用", stats.refs);
    render::kv("体积", format!("{:.1} MB", stats.bytes as f64 / (1024.0 * 1024.0)));
    if !stats.languages.is_empty() {
        let langs = stats
            .languages
            .iter()
            .take(8)
            .map(|(l, n)| format!("{l} {n}"))
            .collect::<Vec<_>>()
            .join(", ");
        render::kv("语言", langs);
    }
}

pub async fn search(ctx: Ctx, args: SearchArgs) -> LoomResult<i32> {
    let query = args.query.join(" ");
    if query.trim().is_empty() {
        return Err(LoomError::Rejected("查询为空".into()));
    }
    let store = ctx.open_index()?;
    let stats = store.stats()?;
    if stats.files == 0 {
        return Err(LoomError::NotFound(
            "索引为空；先运行 `loom index`".into(),
        ));
    }

    // The embedding channel is best-effort: a dead backend degrades to
    // keyword+symbol retrieval, and the note says so (FR-68).
    let embedder = if args.no_vector || ctx.settings.embed_model.trim().is_empty() {
        None
    } else {
        Some(ChannelEmbedder::new(
            ctx.backend.clone(),
            ctx.settings.embed_model.clone(),
        ))
    };
    let result = retrieve(
        &store,
        &ctx.repo,
        &query,
        args.limit,
        embedder.as_ref().map(|e| e as &dyn loom_context::QueryEmbedder),
    )
    .await?;

    if ctx.opts.json {
        let chunks: Vec<_> = result
            .chunks
            .iter()
            .map(|c| {
                json!({
                    "path": c.path,
                    "start_line": c.start_line,
                    "end_line": c.end_line,
                    "score": c.score,
                    "reasons": c.reasons,
                    "lang": c.lang,
                    "has_symbols": c.has_symbols,
                    "content": c.content,
                })
            })
            .collect();
        println!(
            "{}",
            serde_json::to_string_pretty(&json!({
                "query": query,
                "elapsed_ms": result.elapsed_ms,
                "vector_used": result.vector_used,
                "candidates": result.candidates,
                "notes": result.notes,
                "chunks": chunks,
            }))?
        );
        return Ok(exit::OK);
    }

    if result.chunks.is_empty() {
        render::note(&format!("没有命中：{query}"));
        return Ok(exit::OK);
    }
    for c in &result.chunks {
        println!(
            "{}  {:.2}{}",
            c.header(),
            c.score,
            if c.has_symbols { "" } else { "（纯文本命中）" }
        );
        for line in c.content.lines().take(6) {
            println!("    {line}");
        }
        if c.content.lines().count() > 6 {
            println!("    …");
        }
    }
    if !ctx.opts.quiet {
        render::note(&format!(
            "{} 个候选 → {} 个片段，用时 {}ms{}",
            result.candidates,
            result.chunks.len(),
            result.elapsed_ms,
            if result.vector_used { "，已向量重排" } else { "" }
        ));
        for note in &result.notes {
            render::note(&format!("  {note}"));
        }
    }
    Ok(exit::OK)
}

use crate::render;
