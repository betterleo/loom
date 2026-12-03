//! Context engineering: index, hybrid retrieval, budget assembly, layered
//! compression, rules (FR-14..FR-19).
//!
//! The ordering rule for this crate: retrieval decides *what* enters the
//! window, assembly decides *how much*, compression decides *what shape*.
//! None of the three is allowed to silently drop content — every reduction
//! returns a report the trace can show.

pub mod budget;
pub mod compress;
pub mod indexer;
pub mod parse;
pub mod retrieve;
pub mod rules;
pub mod skill;
pub mod store;

pub use budget::{Assembled, Assembler, Segment};
pub use compress::{compact_history, CompactReport, CompressionLevel};
pub use indexer::{IndexOptions, IndexProgress, Indexer};
pub use retrieve::{retrieve, Chunk, QueryEmbedder, RetrievalResult};
pub use rules::{RuleSet, RuleSource};
pub use store::{IndexStats, IndexStore};
