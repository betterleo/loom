//! 与 `tracked.rs` 互为校验的只读视图。
//!
//! `tracked.rs` 的 `DEFERRED` 是单一事实来源（闸门分母由它决定）。本文件
//! 提供三类只读列表，供文档/报告/后续工具引用：
//! - `NOT_IMPLEMENTED`：`DEFERRED` 中"功能未实现"的子集；
//! - `PARTIAL`：`DEFERRED` 中"功能部分实现"的子集（FR-63 自检、NFR-05 密钥）；
//! - `BENCHMARK_ONLY`：功能已实现、其可量化的性能/统计指标（时延、内存、
//!   中断恢复率、跨平台构建、并发命中）顺延 M5 基准专项的子集。
//!
//! 销账规则同 `tracked.rs`：落地并有用例覆盖后从 `DEFERRED` 移除，
//! 并同步从本文件对应列表移除。三处由测试强约束一致性。
#![allow(dead_code)]

pub static NOT_IMPLEMENTED: &[&str] = &["FR-66", "FR-67", "FR-69", "FR-71", "FR-72", "FR-73", "NFR-08"];
// FR-65 外部工具、FR-70 技能注入 已销账（2026-12-03）

pub static PARTIAL: &[&str] = &["NFR-05", "NFR-07", "NFR-09", "NFR-10"];

/// 功能已实现，仅性能指标（时延/内存/中断/可移植）需 M5 专项基准验证。
pub static BENCHMARK_ONLY: &[&str] = &[
    "NFR-01", "NFR-02", "NFR-03", "NFR-04",
    // 功能验收（用例/单测）已覆盖；可量化的性能断言顺延 M5 基准专项：
    // FR-04/06/07 各带时延指标，FR-10 带可移植性，FR-37 带并发命中，
    // 其余子智能体（FR-35/36/38/39）与记忆/事件/工具注册项的核心语义已验证。
    "FR-04", "FR-06", "FR-07", "FR-10", "FR-26",
    "FR-32", "FR-35", "FR-36", "FR-37", "FR-38", "FR-39",
    "FR-43", "FR-44", "FR-45", "FR-46", "FR-48",
];

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tracked::DEFERRED;

    #[test]
    fn mirrors_deferred() {
        let d: Vec<&str> = DEFERRED.iter().map(|(id, _)| *id).collect();
        let listed: Vec<&str> = NOT_IMPLEMENTED
            .iter()
            .copied()
            .chain(PARTIAL.iter().copied())
            .chain(BENCHMARK_ONLY.iter().copied())
            .collect();
        assert_eq!(d.len(), listed.len(), "与 DEFERRED 数量不一致");
        for id in &d {
            assert!(listed.contains(id), "{id} 在 DEFERRED 但未在本文件登记");
        }
    }
}
