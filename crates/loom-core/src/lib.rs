//! Loom core: pure types shared by every layer.
//!
//! Nothing in this crate performs I/O or knows about a specific backend.
//! That is what makes `NFR-07` (new backend = one adapter file) checkable:
//! no other crate ever branches on a backend name.

pub mod accept;
pub mod config;
pub mod cost;
pub mod envelope;
pub mod error;
pub mod event;
pub mod ids;
pub mod i18n;
pub mod memory;
pub mod message;
pub mod plan;
pub mod task;
pub mod trust;
pub mod util;

pub use error::{LoomError, LoomResult};

/// Exit codes are a public contract (FR-11). They are defined once, here.
pub mod exit {
    pub const OK: i32 = 0;
    pub const FAIL: i32 = 1;
    pub const INTERRUPTED: i32 = 2;
    pub const BUDGET: i32 = 3;
    pub const PERMISSION: i32 = 4;
}
