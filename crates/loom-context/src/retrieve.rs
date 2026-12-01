//! Hybrid retrieval (FR-15): full text + exact symbol + one-hop call graph +
//! optional vector rerank, deduplicated and reranked.
//!
//! Every leg is allowed to fail independently. A broken embedding endpoint
//! degrades to lexical retrieval with a recorded note; it never fails the
//! search. That is what keeps the P95 target honest on a single-concurrency
//! local backend.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::time::Instant;

use async_trait::async_trait;
use loom_core::util::{truncate_tokens, TokenEstimator};
use loom_core::LoomResult;
use serde::{Deserialize, Serialize};

use crate::store::IndexStore;

const MAX_CANDIDATES: usize = 40;
const WINDOW_LINES: u32 = 60;
const MERGE_GAP: u32 = 40;
const VECTOR_RERANK_LIMIT: usize = 24;

#[async_trait]
pub trait QueryEmbedder: Send + Sync {
    async fn embed(&self, texts: &[String]) -> LoomResult<Vec<Vec<f32>>>;
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Chunk {
    pub path: String,
    pub start_line: u32,
    pub end_line: u32,
    pub score: f64,
    pub reasons: Vec<String>,
    pub content: String,
    /// FR-19: plain-text-only hits are labelled, never silently mixed in.
    pub has_symbols: bool,
    pub lang: String,
}

impl Chunk {
    pub fn header(&self) -> String {
        let reason = if self.reasons.is_empty() { "相关".to_string() } else { self.reasons.join("，") };
        format!(
            "{}:{}-{}  [{}]{}",
            self.path,
            self.start_line,
            self.end_line,
            reason,
            if self.has_symbols { "" } else { "  无符号信息" }
        )
    }

    pub fn render(&self, max_tokens: u64, est: &TokenEstimator) -> (String, bool) {
        let body = format!("// {}\n{}", self.header(), self.content);
        truncate_tokens(&body, max_tokens, est)
    }
}

#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RetrievalResult {
    pub chunks: Vec<Chunk>,
    pub elapsed_ms: u128,
    pub vector_used: bool,
    pub candidates: usize,
    pub notes: Vec<String>,
}

impl RetrievalResult {
    pub fn is_empty(&self) -> bool {
        self.chunks.is_empty()
    }

    pub fn total_tokens(&self, est: &TokenEstimator) -> u64 {
        self.chunks.iter().map(|c| est.estimate(&c.content)).sum()
    }
}

#[derive(Debug, Clone)]
struct Candidate {
    path: String,
    line: u32,
    score: f64,
    reasons: Vec<String>,
    has_symbols: bool,
}

/// Convenience wrapper used by tests and callers without an embedder.
pub fn retrieve_lexical(
    store: &IndexStore,
    root: &Path,
    query: &str,
    limit: usize,
) -> LoomResult<RetrievalResult> {
    let started = Instant::now();
    let mut r = retrieve_candidates(store, root, query, limit)?;
    r.elapsed_ms = started.elapsed().as_millis();
    Ok(r)
}

pub async fn retrieve(
    store: &IndexStore,
    root: &Path,
    query: &str,
    limit: usize,
    embedder: Option<&dyn QueryEmbedder>,
) -> LoomResult<RetrievalResult> {
    let started = Instant::now();
    let mut result = retrieve_candidates(store, root, query, limit)?;

    if let Some(emb) = embedder {
        match rerank_with_vectors(emb, query, &mut result.chunks).await {
            Ok(true) => result.vector_used = true,
            Ok(false) => result.notes.push("向量重排未产生差异".into()),
            Err(e) => result.notes.push(format!("向量重排跳过：{e}")),
        }
    }

    result.elapsed_ms = started.elapsed().as_millis();
    Ok(result)
}

fn retrieve_candidates(
    store: &IndexStore,
    root: &Path,
    query: &str,
    limit: usize,
) -> LoomResult<RetrievalResult> {
    let mut notes = Vec::new();
    let terms = terms(query);
    if terms.is_empty() {
        return Ok(RetrievalResult { notes: vec!["查询为空".into()], ..Default::default() });
    }

    let mut cands: HashMap<String, Candidate> = HashMap::new();
    let mut symbol_lines: HashMap<String, Vec<(u32, String)>> = HashMap::new();

    // Leg 1: exact/prefix symbol match.
    for term in &terms {
        match store.search_symbols(term, 8) {
            Ok(hits) => {
                for h in hits {
                    let exact = h.name.eq_ignore_ascii_case(term);
                    let score = if exact { 1.0 } else { 0.62 };
                    let reason = if exact {
                        format!("符号精确匹配 {}", h.name)
                    } else {
                        format!("符号前缀匹配 {}", h.name)
                    };
                    symbol_lines
                        .entry(h.path.clone())
                        .or_default()
                        .push((h.line, h.name.clone()));
                    upsert(
                        &mut cands,
                        Candidate {
                            path: h.path,
                            line: h.line,
                            score,
                            reasons: vec![reason],
                            has_symbols: true,
                        },
                    );
                }
            }
            Err(e) => notes.push(format!("符号检索失败：{e}")),
        }
    }

    // Leg 2: full-text (bm25 ranked).
    match store.search_text(query, 16) {
        Ok(hits) => {
            for (rank, h) in hits.iter().enumerate() {
                let score = (0.78 - 0.03 * rank as f64).max(0.3);
                upsert(
                    &mut cands,
                    Candidate {
                        path: h.path.clone(),
                        line: 0,
                        score,
                        reasons: vec!["全文匹配".into()],
                        has_symbols: true,
                    },
                );
            }
        }
        Err(e) => notes.push(format!("全文检索失败：{e}")),
    }

    // Leg 3: one-hop call graph from the strongest symbol matches.
    let mut seeds: Vec<(String, String)> = Vec::new();
    for (path, syms) in &symbol_lines {
        for (_, name) in syms {
            if !seeds.iter().any(|(_, n)| n == name) {
                seeds.push((path.clone(), name.clone()));
            }
        }
    }
    seeds.truncate(3);
    for (_, name) in &seeds {
        match store.callers(name, 6) {
            Ok(refs) => {
                for r in refs {
                    let reason = match &r.from_symbol {
                        Some(f) => format!("调用图一跳：{} 调用 {}", f, name),
                        None => format!("调用图一跳：引用 {}", name),
                    };
                    upsert(
                        &mut cands,
                        Candidate {
                            path: r.path,
                            line: r.line,
                            score: 0.52,
                            reasons: vec![reason],
                            has_symbols: true,
                        },
                    );
                }
            }
            Err(e) => notes.push(format!("调用图扩展失败：{e}")),
        }
    }

    if cands.is_empty() {
        return Ok(RetrievalResult { notes, ..Default::default() });
    }

    let mut list: Vec<Candidate> = cands.into_values().collect();
    list.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    list.truncate(MAX_CANDIDATES);

    let mut chunks: Vec<Chunk> = Vec::new();
    for c in list {
        match build_chunk(store, root, &c, &terms) {
            Some(chunk) => chunks.push(chunk),
            None => notes.push(format!("{} 读取失败或为空，已跳过", c.path)),
        }
    }

    // Merge overlapping windows in the same file so one function is not
    // presented three times with three different reasons.
    let merged = merge_windows(chunks);
    let mut merged: Vec<Chunk> = merged;
    merged.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    let candidates = merged.len();
    merged.truncate(limit.max(1));

    if !merged.iter().any(|c| !c.has_symbols) {
        notes.push("未命中无符号文件".into());
    }

    Ok(RetrievalResult { chunks: merged, elapsed_ms: 0, vector_used: false, candidates, notes })
}

fn upsert(map: &mut HashMap<String, Candidate>, c: Candidate) {
    match map.get_mut(&c.path) {
        Some(existing) => {
            if c.score > existing.score {
                existing.score = c.score;
                if c.line > 0 {
                    existing.line = c.line;
                }
            } else if existing.line == 0 && c.line > 0 {
                existing.line = c.line;
            }
            for r in &c.reasons {
                if !existing.reasons.contains(r) {
                    existing.reasons.push(r.clone());
                }
            }
            existing.has_symbols = existing.has_symbols || c.has_symbols;
        }
        None => {
            map.insert(c.path.clone(), c);
        }
    }
}

fn build_chunk(
    store: &IndexStore,
    root: &Path,
    c: &Candidate,
    terms: &[String],
) -> Option<Chunk> {
    let path = root.join(&c.path);
    let text = std::fs::read_to_string(&path).ok()?;
    if text.trim().is_empty() {
        return None;
    }
    let lines: Vec<&str> = text.lines().collect();
    if lines.is_empty() {
        return None;
    }

    let mut start = if c.line > 1 { c.line - 1 } else { 1 };
    if c.line == 0 {
        start = locate_line(&lines, terms).unwrap_or(1);
    }
    let start_idx = (start.saturating_sub(1) as usize).min(lines.len() - 1);
    let end_idx = (start_idx + WINDOW_LINES as usize).min(lines.len());
    let content = lines[start_idx..end_idx].join("\n");

    // The index knows whether this file had symbols; a text hit alone cannot.
    let record = store.file_record(&c.path).ok().flatten();
    let has_symbols = record.as_ref().map(|r| r.has_symbols).unwrap_or(c.has_symbols);
    let lang = record.map(|r| r.lang).unwrap_or_else(|| {
        PathBuf::from(&c.path)
            .extension()
            .and_then(|e| e.to_str())
            .and_then(crate::parse::language_name)
            .unwrap_or("plain")
            .to_string()
    });

    Some(Chunk {
        path: c.path.clone(),
        start_line: start_idx as u32 + 1,
        end_line: end_idx as u32,
        score: c.score,
        reasons: c.reasons.clone(),
        content,
        has_symbols,
        lang,
    })
}

fn locate_line(lines: &[&str], terms: &[String]) -> Option<u32> {
    for (i, line) in lines.iter().enumerate() {
        for t in terms {
            if line.contains(t.as_str()) {
                return Some((i as u32 + 1).saturating_sub(2).max(1));
            }
        }
    }
    None
}

fn merge_windows(chunks: Vec<Chunk>) -> Vec<Chunk> {
    let mut by_path: HashMap<String, Vec<Chunk>> = HashMap::new();
    for c in chunks {
        by_path.entry(c.path.clone()).or_default().push(c);
    }

    let mut out = Vec::new();
    for (_, mut group) in by_path {
        group.sort_by_key(|c| c.start_line);
        let mut merged: Vec<Chunk> = Vec::new();
        for c in group {
            match merged.last_mut() {
                Some(prev) if c.start_line <= prev.end_line + MERGE_GAP => {
                    if c.score > prev.score {
                        prev.score = c.score;
                    }
                    for r in &c.reasons {
                        if !prev.reasons.contains(r) {
                            prev.reasons.push(r.clone());
                        }
                    }
                    prev.end_line = prev.end_line.max(c.end_line);
                    if c.content.len() > prev.content.len() {
                        prev.content = c.content;
                    }
                }
                _ => merged.push(c),
            }
        }
        out.extend(merged);
    }
    out
}

async fn rerank_with_vectors(
    emb: &dyn QueryEmbedder,
    query: &str,
    chunks: &mut [Chunk],
) -> LoomResult<bool> {
    if chunks.is_empty() {
        return Ok(false);
    }
    let n = chunks.len().min(VECTOR_RERANK_LIMIT);
    let mut inputs = Vec::with_capacity(n + 1);
    inputs.push(query.to_string());
    for c in chunks.iter().take(n) {
        inputs.push(c.content.chars().take(1500).collect());
    }
    let vecs = emb.embed(&inputs).await?;
    if vecs.len() != inputs.len() || vecs[0].is_empty() {
        return Ok(false);
    }
    let q = &vecs[0];
    for (i, c) in chunks.iter_mut().take(n).enumerate() {
        let cos = cosine(q, &vecs[i + 1]);
        let cos_norm = ((cos + 1.0) / 2.0).clamp(0.0, 1.0) as f64;
        // Lexical score stays dominant; vectors break ties and catch synonyms.
        c.score = c.score * 0.6 + cos_norm * 0.4;
        if cos > 0.55 {
            c.reasons.push(format!("向量相似度 {:.2}", cos));
        }
    }
    chunks.sort_by(|a, b| b.score.partial_cmp(&a.score).unwrap_or(std::cmp::Ordering::Equal));
    Ok(true)
}

fn cosine(a: &[f32], b: &[f32]) -> f32 {
    if a.len() != b.len() || a.is_empty() {
        return 0.0;
    }
    let (mut dot, mut na, mut nb) = (0.0f32, 0.0f32, 0.0f32);
    for i in 0..a.len() {
        dot += a[i] * b[i];
        na += a[i] * a[i];
        nb += b[i] * b[i];
    }
    if na == 0.0 || nb == 0.0 {
        return 0.0;
    }
    dot / (na.sqrt() * nb.sqrt())
}

/// Query terms. CamelCase and snake_case are split so `readFile` matches
/// `read_file` in symbol tables.
pub fn terms(query: &str) -> Vec<String> {
    let mut out: Vec<String> = Vec::new();
    for raw in query.split(|c: char| {
        c.is_whitespace() || matches!(c, ',' | '，' | '。' | ';' | '；' | ':' | '：' | '(' | ')' | '[' | ']' | '"' | '\'' | '`')
    }) {
        for part in split_ident(raw) {
            let p = part.trim_matches(|c: char| !c.is_alphanumeric() && c != '_');
            if p.chars().count() < 2 {
                continue;
            }
            let p = p.to_string();
            if !out.iter().any(|x| x == &p) {
                out.push(p);
            }
            if out.len() >= 12 {
                return out;
            }
        }
    }
    out
}

fn split_ident(s: &str) -> Vec<String> {
    if s.is_empty() {
        return vec![];
    }
    let mut parts = Vec::new();
    for snake in s.split('_') {
        if snake.is_empty() {
            continue;
        }
        // camelCase / PascalCase boundaries.
        let mut cur = String::new();
        let mut prev_lower = false;
        for ch in snake.chars() {
            if ch.is_uppercase() && prev_lower {
                if !cur.is_empty() {
                    parts.push(std::mem::take(&mut cur));
                }
            }
            prev_lower = ch.is_lowercase() || ch.is_numeric();
            cur.push(ch);
        }
        if !cur.is_empty() {
            parts.push(cur);
        }
    }
    if parts.is_empty() {
        vec![s.to_string()]
    } else {
        parts
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::parse;
    use crate::store::{FileRecord, IndexStore};
    use std::path::PathBuf;

    fn fixture() -> (PathBuf, IndexStore) {
        let dir = std::env::temp_dir().join(format!("loom-ret-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        let a = "pub fn alpha() {\n    beta();\n}\n\npub fn beta() {\n    println!(\"beta\");\n}\n";
        let b = "use crate::alpha;\n\npub fn caller() {\n    alpha();\n}\n";
        let c = "# 说明文档\n\n这里讨论数据库迁移策略与回滚步骤。\n";
        std::fs::write(dir.join("src/lib.rs"), a).unwrap();
        std::fs::write(dir.join("src/use.rs"), b).unwrap();
        std::fs::write(dir.join("NOTES.md"), c).unwrap();

        let store = IndexStore::in_memory().unwrap();
        for (rel, body) in [("src/lib.rs", a), ("src/use.rs", b), ("NOTES.md", c)] {
            let ext = PathBuf::from(rel).extension().unwrap().to_string_lossy().to_string();
            let p = parse::parse(&ext, body);
            store
                .upsert(
                    &FileRecord {
                        path: rel.into(),
                        lang: p.lang.clone(),
                        hash: "h".into(),
                        size: body.len() as u64,
                        lines: body.lines().count(),
                        summary: "s".into(),
                        has_symbols: p.has_symbols,
                    },
                    &p.symbols,
                    &p.references,
                    body,
                )
                .unwrap();
        }
        (dir, store)
    }

    #[test]
    fn symbol_query_hits_definition() {
        let (dir, store) = fixture();
        let r = retrieve_lexical(&store, &dir, "beta", 5).unwrap();
        assert!(!r.is_empty());
        assert!(r.chunks.iter().any(|c| c.path == "src/lib.rs" && c.content.contains("fn beta")));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn call_graph_expands_one_hop() {
        let (dir, store) = fixture();
        let r = retrieve_lexical(&store, &dir, "alpha", 8).unwrap();
        assert!(r.chunks.iter().any(|c| c.path == "src/use.rs"), "caller file must appear");
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn cjk_full_text_works_and_is_labelled() {
        let (dir, store) = fixture();
        let r = retrieve_lexical(&store, &dir, "数据库迁移", 5).unwrap();
        let hit = r.chunks.iter().find(|c| c.path == "NOTES.md").expect("cjk hit");
        assert!(!hit.has_symbols);
        assert!(hit.header().contains("无符号信息"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn camel_case_terms_split() {
        let t = terms("readFile foo_bar");
        assert!(t.contains(&"read".to_string()));
        assert!(t.contains(&"File".to_string()));
        assert!(t.contains(&"foo".to_string()));
        assert!(t.contains(&"bar".to_string()));
    }

    #[test]
    fn empty_query_is_empty_result() {
        let (dir, store) = fixture();
        let r = retrieve_lexical(&store, &dir, "   ", 5).unwrap();
        assert!(r.is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn windows_in_one_file_are_merged() {
        let (dir, store) = fixture();
        let r = retrieve_lexical(&store, &dir, "alpha beta", 10).unwrap();
        let lib_hits = r.chunks.iter().filter(|c| c.path == "src/lib.rs").count();
        assert_eq!(lib_hits, 1, "same file must not repeat");
        std::fs::remove_dir_all(&dir).ok();
    }
}
