//! Persistence layer.
//!
//! Storage selection follows one rule: structured queries go to SQLite,
//! immutable time-ordered facts go to append-only files, large objects go to
//! the filesystem. The three never overlap.

pub mod checkpoint;
pub mod db;
pub mod eventlog;
pub mod layout;

pub use checkpoint::Checkpoint;
pub use db::{Db, MemoryRow, SessionRow};
pub use eventlog::{RecoveryOutcome, SessionLog};
pub use layout::LoomLayout;
