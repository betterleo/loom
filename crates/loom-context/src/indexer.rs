//! Repository indexing (FR-14).
//!
//! Incremental by content hash, so a single changed file costs one read + one
//! parse. Unknown extensions are still indexed as plain text (FR-19): a search
//! that returns nothing is worse than a search that returns an unlabelled hit.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::time::Instant;

use loom_core::util::sha256_hex;
use loom_core::LoomResult;

use crate::parse;
use crate::store::{FileRecord, IndexStore};

/// Directories that never contain user source worth indexing.
const SKIP_DIRS: &[&str] = &[
    ".git", ".loom", ".hg", ".svn", "node_modules", "target", "dist", "build", "out",
    ".venv", "venv", "env", "__pycache__", ".mypy_cache", ".pytest_cache", ".ruff_cache",
    ".next", ".nuxt", ".cache", ".idea", ".vscode", ".gradle", ".terraform", "vendor",
    "Pods", "DerivedData", ".DS_Store",
];

#[derive(Debug, Clone)]
pub struct IndexOptions {
    pub max_file_kb: u64,
    pub extra_excludes: Vec<String>,
    /// Empty means every supported language plus plain text.
    pub only_languages: Vec<String>,
    /// Hard ceiling on files scanned, a guard against pointing at `/`.
    pub max_files: usize,
}

impl Default for IndexOptions {
    fn default() -> Self {
        Self { max_file_kb: 1024, extra_excludes: vec![], only_languages: vec![], max_files: 200_000 }
    }
}

#[derive(Debug, Clone, Default)]
pub struct IndexProgress {
    pub scanned: usize,
    pub indexed: usize,
    pub unchanged: usize,
    pub removed: usize,
    pub binary_skipped: usize,
    pub too_large: usize,
    pub filtered: usize,
    pub errors: usize,
    pub bytes: u64,
    pub elapsed_ms: u128,
}

impl IndexProgress {
    pub fn summary(&self) -> String {
        format!(
            "扫描 {} 文件，更新 {}，未变 {}，删除 {}，跳过（二进制 {} / 过大 {} / 过滤 {}），错误 {}，{:.1} MB，{:.2}s",
            self.scanned,
            self.indexed,
            self.unchanged,
            self.removed,
            self.binary_skipped,
            self.too_large,
            self.filtered,
            self.errors,
            self.bytes as f64 / (1024.0 * 1024.0),
            self.elapsed_ms as f64 / 1000.0
        )
    }
}

pub struct Indexer<'a> {
    store: &'a IndexStore,
    root: PathBuf,
}

impl<'a> Indexer<'a> {
    pub fn new(store: &'a IndexStore, root: impl Into<PathBuf>) -> Self {
        Self { store, root: root.into() }
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    /// Full (but incremental-by-hash) pass. Files that vanished from disk are
    /// removed from the index in the same pass.
    pub fn index_all(&self, opts: &IndexOptions) -> LoomResult<IndexProgress> {
        let started = Instant::now();
        let mut p = IndexProgress::default();

        let existing: HashMap<String, String> = self
            .store
            .indexed_paths()?
            .into_iter()
            .filter_map(|path| self.store.file_hash(&path).ok().flatten().map(|h| (path, h)))
            .collect();

        let mut seen: HashSet<String> = HashSet::new();

        let walker = self.walker(opts);
        for entry in walker {
            if p.scanned >= opts.max_files {
                break;
            }
            let Ok(entry) = entry else {
                p.errors += 1;
                continue;
            };
            if !entry.file_type().map(|t| t.is_file()).unwrap_or(false) {
                continue;
            }
            p.scanned += 1;
            let path = entry.path();
            let rel = match self.relative(path) {
                Some(r) => r,
                None => continue,
            };

            let meta = match entry.metadata() {
                Ok(m) => m,
                Err(_) => {
                    p.errors += 1;
                    continue;
                }
            };
            let size = meta.len();
            if size > opts.max_file_kb * 1024 {
                p.too_large += 1;
                continue;
            }

            let bytes = match std::fs::read(path) {
                Ok(b) => b,
                Err(_) => {
                    p.errors += 1;
                    continue;
                }
            };
            if looks_binary(&bytes) {
                p.binary_skipped += 1;
                continue;
            }

            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();

            if !opts.only_languages.is_empty() {
                let lang = parse::language_name(&ext).unwrap_or("plain");
                if !opts.only_languages.iter().any(|l| l.eq_ignore_ascii_case(lang)) {
                    p.filtered += 1;
                    continue;
                }
            }

            let hash = sha256_hex(&bytes);
            seen.insert(rel.clone());
            if existing.get(&rel).map(|h| h == &hash).unwrap_or(false) {
                p.unchanged += 1;
                continue;
            }

            let source = String::from_utf8_lossy(&bytes);
            match self.index_one(&rel, &ext, &source, &hash, size) {
                Ok(_) => {
                    p.indexed += 1;
                    p.bytes += size;
                }
                Err(e) => {
                    p.errors += 1;
                    tracing::warn!(path = %rel, error = %e, "索引单个文件失败");
                }
            }
        }

        for path in existing.keys() {
            if !seen.contains(path) {
                if self.store.remove(path).is_ok() {
                    p.removed += 1;
                }
            }
        }

        p.elapsed_ms = started.elapsed().as_millis();
        let _ = self.store.set_meta("last_index_at", &loom_core::util::now_rfc3339());
        let _ = self.store.set_meta("last_index_summary", &p.summary());
        Ok(p)
    }

    /// Reindex a specific set of files. Used by the file watcher so a single
    /// edit is visible well inside the one-second requirement (FR-14).
    pub fn index_paths(&self, paths: &[PathBuf], opts: &IndexOptions) -> LoomResult<IndexProgress> {
        let started = Instant::now();
        let mut p = IndexProgress::default();
        for path in paths {
            let Some(rel) = self.relative(path) else { continue };
            let Ok(meta) = std::fs::metadata(path) else {
                if self.store.remove(&rel).is_ok() {
                    p.removed += 1;
                }
                continue;
            };
            if !meta.is_file() {
                continue;
            }
            p.scanned += 1;
            if meta.len() > opts.max_file_kb * 1024 {
                p.too_large += 1;
                continue;
            }
            let Ok(bytes) = std::fs::read(path) else {
                p.errors += 1;
                continue;
            };
            if looks_binary(&bytes) {
                p.binary_skipped += 1;
                continue;
            }
            let ext = path
                .extension()
                .and_then(|e| e.to_str())
                .unwrap_or("")
                .to_ascii_lowercase();
            let hash = sha256_hex(&bytes);
            if self.store.file_hash(&rel)?.as_deref() == Some(hash.as_str()) {
                p.unchanged += 1;
                continue;
            }
            let source = String::from_utf8_lossy(&bytes);
            match self.index_one(&rel, &ext, &source, &hash, meta.len()) {
                Ok(_) => {
                    p.indexed += 1;
                    p.bytes += meta.len();
                }
                Err(_) => p.errors += 1,
            }
        }
        p.elapsed_ms = started.elapsed().as_millis();
        Ok(p)
    }

    fn index_one(
        &self,
        rel: &str,
        ext: &str,
        source: &str,
        hash: &str,
        size: u64,
    ) -> LoomResult<()> {
        let parsed = parse::parse(ext, source);
        let lines = source.lines().count().max(1);
        let summary = summarize(&parsed, lines);
        let rec = FileRecord {
            path: rel.to_string(),
            lang: parsed.lang.clone(),
            hash: hash.to_string(),
            size,
            lines,
            summary,
            has_symbols: parsed.has_symbols,
        };
        // Cap what goes into FTS: a 1MB generated file must not dominate the
        // index, and snippets beyond a few hundred lines are never useful.
        let body: String = if source.len() > 512 * 1024 {
            source.chars().take(512 * 1024).collect()
        } else {
            source.to_string()
        };
        self.store.upsert(&rec, &parsed.symbols, &parsed.references, &body)
    }

    fn walker(&self, opts: &IndexOptions) -> ignore::Walk {
        let extra: HashSet<String> = opts.extra_excludes.iter().cloned().collect();
        let mut b = ignore::WalkBuilder::new(&self.root);
        b.hidden(false)
            .git_ignore(true)
            .git_global(true)
            .git_exclude(true)
            .parents(true)
            .follow_links(false)
            .filter_entry(move |e| {
                let is_dir = e.file_type().map(|t| t.is_dir()).unwrap_or(false);
                if !is_dir {
                    return true;
                }
                let name = e.file_name().to_string_lossy().to_string();
                !SKIP_DIRS.contains(&name.as_str()) && !extra.contains(&name)
            });
        b.build()
    }

    fn relative(&self, path: &Path) -> Option<String> {
        let rel = path.strip_prefix(&self.root).ok()?;
        let s = rel.to_string_lossy().replace('\\', "/");
        if s.is_empty() {
            None
        } else {
            Some(s)
        }
    }
}

fn summarize(parsed: &parse::ParsedFile, lines: usize) -> String {
    if !parsed.has_symbols {
        return format!("{} · {} 行 · 无符号信息（纯文本检索）", parsed.lang, lines);
    }
    let mut names: Vec<String> = parsed
        .symbols
        .iter()
        .take(6)
        .map(|s| format!("{} {}", s.kind, s.name))
        .collect();
    if parsed.symbols.len() > 6 {
        names.push(format!("… 共 {} 个", parsed.symbols.len()));
    }
    format!(
        "{} · {} 行 · {} 个符号 · {}",
        parsed.lang,
        lines,
        parsed.symbols.len(),
        names.join(", ")
    )
}

/// A NUL byte in the first 8KB is the cheapest reliable binary signal.
fn looks_binary(bytes: &[u8]) -> bool {
    let head = &bytes[..bytes.len().min(8192)];
    head.contains(&0)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn fixture() -> PathBuf {
        let dir = std::env::temp_dir().join(format!("loom-idx-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(dir.join("src")).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn alpha() {}\npub struct Beta;\n").unwrap();
        std::fs::write(dir.join("README.md"), "# Title\n\nSome text about alpha.\n").unwrap();
        std::fs::write(dir.join("logo.bin"), [0u8, 1, 2, 3]).unwrap();
        dir
    }

    #[test]
    fn indexes_known_and_unknown_files() {
        let dir = fixture();
        let store = IndexStore::in_memory().unwrap();
        let ix = Indexer::new(&store, &dir);
        let p = ix.index_all(&IndexOptions::default()).unwrap();
        assert_eq!(p.indexed, 2, "{}", p.summary());
        assert_eq!(p.binary_skipped, 1);
        let stats = store.stats().unwrap();
        assert_eq!(stats.files, 2);
        assert!(stats.languages.iter().any(|(l, _)| l == "rust"));
        assert!(stats.languages.iter().any(|(l, _)| l == "plain"));
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn unchanged_files_are_skipped() {
        let dir = fixture();
        let store = IndexStore::in_memory().unwrap();
        let ix = Indexer::new(&store, &dir);
        ix.index_all(&IndexOptions::default()).unwrap();
        let p2 = ix.index_all(&IndexOptions::default()).unwrap();
        assert_eq!(p2.indexed, 0);
        assert_eq!(p2.unchanged, 2);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn changed_file_is_reindexed() {
        let dir = fixture();
        let store = IndexStore::in_memory().unwrap();
        let ix = Indexer::new(&store, &dir);
        ix.index_all(&IndexOptions::default()).unwrap();
        std::fs::write(dir.join("src/lib.rs"), "pub fn gamma() {}\n").unwrap();
        let p = ix.index_paths(&[dir.join("src/lib.rs")], &IndexOptions::default()).unwrap();
        assert_eq!(p.indexed, 1);
        assert!(store.search_symbols("gamma", 5).unwrap().len() == 1);
        assert!(store.search_symbols("alpha", 5).unwrap().is_empty());
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn deleted_files_are_removed() {
        let dir = fixture();
        let store = IndexStore::in_memory().unwrap();
        let ix = Indexer::new(&store, &dir);
        ix.index_all(&IndexOptions::default()).unwrap();
        std::fs::remove_file(dir.join("README.md")).unwrap();
        let p = ix.index_all(&IndexOptions::default()).unwrap();
        assert_eq!(p.removed, 1);
        assert_eq!(store.stats().unwrap().files, 1);
        std::fs::remove_dir_all(&dir).ok();
    }

    #[test]
    fn large_files_are_skipped() {
        let dir = fixture();
        std::fs::write(dir.join("big.rs"), "x".repeat(4096)).unwrap();
        let store = IndexStore::in_memory().unwrap();
        let ix = Indexer::new(&store, &dir);
        let mut opts = IndexOptions::default();
        opts.max_file_kb = 1;
        let p = ix.index_all(&opts).unwrap();
        assert_eq!(p.too_large, 1);
        std::fs::remove_dir_all(&dir).ok();
    }
}
