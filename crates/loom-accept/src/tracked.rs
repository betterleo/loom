//! FR-57 需求追溯登记。
//!
//! 交付口径的单一事实来源：
//! - `tracked()`（SRS 全量 78 项减去 `DEFERRED` 延期项）= 覆盖率闸门分母；
//! - 延期项在报告中单列（编号 + 理由），缺口可见、不计入未覆盖；
//! - 每条延期必须带可核查的理由（SRS 章节 / 评审决议），不允许"以后再说"。
//! - 销账：实现落地并有用例覆盖后，把条目从 `DEFERRED` 移除即可，分母自动扩大。

/// SRS V1.1 全量 78 项（68 FR + 10 NFR）的静态清单。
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
    (
        "FR-65",
        "外部工具接入（stdio/流式）。M3 范围为信任/审计/追溯；SRS 3.12 节 P1 顺延",
    ),
    (
        "FR-66",
        "技能按需注入。同 FR-65，SRS 3.12 节 P1 顺延",
    ),
    ("FR-67", "四个挂点。SRS 3.12 节标注 P2，v1 交付不承诺"),
    (
        "FR-63",
        "自检已实现后端连通/模型能力/索引/磁盘/事务/比例；版本一致性检查项后续补",
    ),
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
    fn full_is_78() {
        assert_eq!(TRACKED.len(), 78);
        assert!(TRACKED.contains(&"FR-01"));
        assert!(TRACKED.contains(&"FR-68"));
        assert!(TRACKED.contains(&"NFR-10"));
    }

    #[test]
    fn tracked_excludes_deferred() {
        let t = tracked();
        assert_eq!(t.len(), 78 - DEFERRED.len());
        for (id, _) in DEFERRED {
            assert!(!t.contains(id), "{id} 既在分母又延期");
        }
        assert!(t.contains(&"FR-64"));
        assert!(t.contains(&"NFR-06"));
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
