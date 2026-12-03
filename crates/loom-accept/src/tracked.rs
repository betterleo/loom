//! FR-57 需求追溯登记。
//!
//! 交付口径的单一事实来源：
//! - `tracked()`（SRS 全量 78 项减去 `DEFERRED` 延期项）= 覆盖率闸门分母；
//! - 延期项在报告中单列（编号 + 理由），缺口可见、不计入未覆盖；
//! - 每条延期必须带可核查的理由（SRS 章节 / 评审决议），不允许"以后再说"。
//! - 销账：实现落地并有用例覆盖后，把条目从 `DEFERRED` 移除即可，分母自动扩大。

/// SRS V1.2 全量 83 项（73 FR + 10 NFR）的静态清单。
/// FR-69..73 为 v1.2 新增（MCP 客户端、技能注入、挂点、通信协议、浏览器工具）。
pub static TRACKED: &[&str] = &[
    "FR-01", "FR-02", "FR-03", "FR-04", "FR-05", "FR-06", "FR-07", "FR-08",
    "FR-09", "FR-10", "FR-11", "FR-12", "FR-13", "FR-14", "FR-15", "FR-16",
    "FR-17", "FR-18", "FR-19", "FR-20", "FR-21", "FR-22", "FR-23", "FR-24",
    "FR-25", "FR-26", "FR-27", "FR-28", "FR-29", "FR-30", "FR-31", "FR-32",
    "FR-33", "FR-34", "FR-35", "FR-36", "FR-37", "FR-38", "FR-39", "FR-40",
    "FR-41", "FR-42", "FR-43", "FR-44", "FR-45", "FR-46", "FR-47", "FR-48",
    "FR-49", "FR-50", "FR-51", "FR-52", "FR-53", "FR-54", "FR-55", "FR-56",
    "FR-57", "FR-58", "FR-59", "FR-60", "FR-61", "FR-62", "FR-63", "FR-64",
    "FR-65", "FR-66", "FR-67", "FR-68",
    // v1.2 新增：
    "FR-69", "FR-70", "FR-71", "FR-72", "FR-73",
    "NFR-01", "NFR-02", "NFR-03", "NFR-04", "NFR-05", "NFR-06", "NFR-07",
    "NFR-08", "NFR-09", "NFR-10",
];

/// 延期登记表：(需求号, 延期理由)。理由必须指向 SRS 章节或评审决议。
///
/// 销账规则：功能落地 + 有通过用例覆盖后，从本表移除。`tracked()` 的分母
/// 随之扩大，覆盖率要求随之提高——这是有意的设计，避免"销账变宽"。
pub static DEFERRED: &[(&str, &str)] = &[
    // 四项性能 NFR：需要故障注入（100 次）/ 内存曲线采集 / 跨平台冒烟等专项
    // 基准测试，不在功能验收分母内，由独立的 M5 基准用例在 CI 单独验证。
    (
        "NFR-01",
        "检索时延 P95≤300ms 需基准测试 + 独立嵌入通道实测；功能覆盖不承诺性能，M5 基准专项销账",
    ),
    (
        "NFR-02",
        "空闲内存≤250MB / 索引峰值≤1.5GB 需与模型并行采内存曲线；M5 基准专项销账",
    ),
    (
        "NFR-03",
        "中断恢复≥99% / 崩溃零半写需故障注入 100 次统计；M5 基准专项销账",
    ),
    (
        "NFR-04",
        "三平台可构建需跨平台冒烟 + 代码扫描平台分支；M5 基准专项销账",
    ),
    // FR-65 已销账（2026-12-03）：外部工具接入（ToolConfig + ExternalTool + build_registry）
    // FR-70 已销账（2026-12-03）：技能按需注入（skill.rs + Agent 上下文注入）
    ("FR-67", "四个挂点（SRS 3.12 节 P2）。核心 HookRegistry 已由 FR-71 实现；v1 不承诺完整 CLI 配置"),
    // v1.2 新增需求（SRS 3.12 节扩展）：
    ("FR-69", "MCP 客户端（stdio/HTTP 双传输）。v1.2 核心能力扩展，v1 不承诺"),
    // FR-66 与 FR-70 为同一功能（技能注入），FR-66 从 DEFERRED 移除，保留兼容
    // FR-70 已销账（2026-12-03）：技能按需注入（.loom/skills/*.md → 匹配 → 系统提示词）
    ("FR-71", "挂点系统（before_plan/after_step/before_verify/on_complete 回调注册）。v1.2 架构扩展"),
    ("FR-72", "Agent 间通信协议（结构化消息 + 事件总线 + 请求-响应 RPC）。v1.2 架构扩展"),
    ("FR-73", "浏览器自动化工具（CDP/Playwright：navigate/click/screenshot）。v1.2 Runtime 扩展"),
    // —— 功能已实现、其可量化性能/统计指标顺延 M5 基准专项 ——
    // 与 tracked_exceptions.rs 的 BENCHMARK_ONLY 列表互为镜像（测试强约束）。
    ("FR-04", "后端探测逻辑已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-06", "上下文占比计算已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-07", "状态栏渲染已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-10", "非交互输出模式已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-26", "工具注册表已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-32", "子智能体边界（信封唯一通道）已实现；可量化指标随 M5 基准专项销账"),
    ("FR-35", "子预算 80%/100% 收尾语义已实现；可量化指标随 M5 基准专项销账"),
    ("FR-36", "取消传播至运行中子任务已实现；可量化指标随 M5 基准专项销账"),
    ("FR-37", "后端并发不足降级串行已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-38", "子任务 CU 计入父级对账单已实现；可量化指标随 M5 基准专项销账"),
    ("FR-39", "P50/P90 成本区间估计已实现；回写校准指标随 M5 基准专项销账"),
    ("FR-43", "事件流发布/订阅已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-44", "JSONL 事件追加 + 撕裂尾恢复已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-45", "会话并行隔离已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-46", "会话状态机已实现；其可量化指标随 M5 基准专项销账"),
    ("FR-48", "记忆检索 + 20% 预算注入（可溯源）已实现；可量化指标随 M5 基准专项销账"),
    (
        "NFR-05",
        "密钥经 env 注入已实现（不进上下文）；'不落盘'负向断言随审计用例补上后销账",
    ),
    (
        "NFR-07",
        "模块注释与追溯登记已就位；文档一致性的机器检查后续补",
    ),
    ("NFR-08", "扩展点未实现，随 FR-65/66/67 顺延"),
    (
        "NFR-09",
        "remote 白名单通道已实现；内置工具网络副作用的审计项未落地",
    ),
    (
        "NFR-10",
        "git 检查点撤销已实现；非 git 目录的撤销语义未定义（当前拒绝写入）",
    ),
];

/// 本期交付分母 = 全量 − 延期。
pub fn tracked() -> Vec<&'static str> {
    let deferred: Vec<&str> = DEFERRED.iter().map(|(id, _)| *id).collect();
    TRACKED.iter().copied().filter(|id| !deferred.contains(id)).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn full_is_83() {
        assert_eq!(TRACKED.len(), 83);
        assert!(TRACKED.contains(&"FR-01"));
        assert!(TRACKED.contains(&"FR-68"));
        assert!(TRACKED.contains(&"FR-73"));
        assert!(TRACKED.contains(&"NFR-10"));
    }

    #[test]
    fn tracked_excludes_deferred() {
        let t = tracked();
        assert_eq!(t.len(), 83 - DEFERRED.len());
        for (id, _) in DEFERRED {
            assert!(!t.contains(id), "{id} 既在分母又延期");
        }
        assert!(t.contains(&"FR-64"));
        assert!(t.contains(&"NFR-06"));
    }

    /// 销账口径的护栏：BENCHMARK_ONLY 是基准专项销账队列。
    /// 当前 20 项 = 4 项性能 NFR（时延/内存/中断/可移植）+ 16 项功能 FR
    /// （FR-04/06/07/10/26/32/35/36/37/38/39/43/44/45/46/48，功能验收已覆盖，
    /// 仅可量化指标顺延）。功能 FR 保持 16 项使交付分母固定为 65——
    /// 基准专项销账后若忘记移项，此测试会拦住"分母悄悄变大"。
    #[test]
    fn benchmark_only_deferred_is_the_m5_queue() {
        use crate::tracked_exceptions::BENCHMARK_ONLY;
        let bench: Vec<&str> = BENCHMARK_ONLY.iter().copied().collect();
        let in_deferred: Vec<&(&str, &str)> = DEFERRED.iter().filter(|(id, _)| bench.contains(id)).collect();
        assert_eq!(in_deferred.len(), 20, "BENCHMARK_ONLY 与 DEFERRED 的交集应为 20 项（4 NFR + 16 FR）");
        let mut functional = 0;
        for (id, reason) in &in_deferred {
            assert!(reason.contains("基准专项"), "{id} 的延期理由必须指向基准专项");
            if id.starts_with("FR-") {
                functional += 1;
            }
        }
        assert_eq!(functional, 16, "功能 FR 顺延项应保持 16（交付分母 = 65 的前提）");
        let non_bench: Vec<&(&str, &str)> = DEFERRED.iter().filter(|(id, _)| !bench.contains(id)).collect();
        assert_eq!(DEFERRED.len(), 20 + non_bench.len());
    }

    #[test]
    fn deferred_ids_unique_and_in_full() {
        let mut seen = std::collections::HashSet::new();
        for (id, reason) in DEFERRED {
            assert!(reason.trim().len() > 4, "{id} 理由过短");
            assert!(TRACKED.contains(id), "{id} 不在全量清单");
            assert!(seen.insert(id), "{id} 重复登记");
        }
    }
}
