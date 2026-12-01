use std::fmt;

pub type LoomResult<T> = Result<T, LoomError>;

/// Every variant maps onto exactly one exit code (FR-11) and, per NFR-06,
/// carries a `next_action` the user can actually run.
#[derive(Debug)]
pub enum LoomError {
    Config(String),
    NotFound(String),
    PermissionDenied(String),
    BudgetExceeded(String),
    Interrupted(String),
    Rejected(String),
    Backend { backend: String, message: String },
    Tool { tool: String, message: String },
    Verify(String),
    Network(String),
    Timeout(String),
    Io(std::io::Error),
    Json(serde_json::Error),
    Toml(String),
    Db(String),
    Internal(String),
}

impl LoomError {
    pub fn exit_code(&self) -> i32 {
        use crate::exit;
        match self {
            LoomError::Interrupted(_) => exit::INTERRUPTED,
            LoomError::BudgetExceeded(_) => exit::BUDGET,
            LoomError::PermissionDenied(_) => exit::PERMISSION,
            _ => exit::FAIL,
        }
    }

    /// NFR-06: an error message must always tell the user what to do next.
    pub fn next_action(&self) -> String {
        match self {
            LoomError::Config(_) => "运行 `loom doctor --fix` 检查配置，或手动编辑 .loom/config.toml".into(),
            LoomError::NotFound(_) => "运行 `loom doctor` 确认环境，或检查拼写".into(),
            LoomError::PermissionDenied(_) => "用 `loom trust --show` 查看当前级别，`loom trust --set L2` 显式升级".into(),
            LoomError::BudgetExceeded(_) => "用 `loom cost --session <id>` 查看分解，或提高 `--budget`".into(),
            LoomError::Interrupted(_) => "用 `loom resume` 从最近检查点续跑".into(),
            LoomError::Rejected(_) => "检查计划后重新运行，或缩小任务范围".into(),
            LoomError::Backend { .. } => "运行 `loom doctor` 检查后端连通性，确认模型已下载".into(),
            LoomError::Tool { .. } => "查看 `loom sessions --all` 中的工具调用记录".into(),
            LoomError::Verify(_) => "查看 `.loom/sessions/` 下的验证输出".into(),
            LoomError::Network(_) => "默认不出网；如确需访问，用 `loom trust --set L2` 并配置 remote.allowlist".into(),
            LoomError::Timeout(_) => "增大超时或缩小任务；当前默认单命令 120 秒".into(),
            LoomError::Io(_) => "检查路径权限与磁盘余量（`loom doctor`）".into(),
            LoomError::Json(_) | LoomError::Toml(_) => "校验配置文件语法：`loom doctor --fix`".into(),
            LoomError::Db(_) => "备份 .loom/memory.db 后运行 `loom doctor --fix` 重建索引".into(),
            LoomError::Internal(_) => "这是缺陷，请附上 `--json` 输出提交问题".into(),
        }
    }
}

impl fmt::Display for LoomError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            LoomError::Config(m) => write!(f, "配置错误: {m}"),
            LoomError::NotFound(m) => write!(f, "未找到: {m}"),
            LoomError::PermissionDenied(m) => write!(f, "权限拒绝: {m}"),
            LoomError::BudgetExceeded(m) => write!(f, "预算超支: {m}"),
            LoomError::Interrupted(m) => write!(f, "已中断: {m}"),
            LoomError::Rejected(m) => write!(f, "已拒绝: {m}"),
            LoomError::Backend { backend, message } => write!(f, "后端 {backend} 失败: {message}"),
            LoomError::Tool { tool, message } => write!(f, "工具 {tool} 失败: {message}"),
            LoomError::Verify(m) => write!(f, "验证失败: {m}"),
            LoomError::Network(m) => write!(f, "网络错误: {m}"),
            LoomError::Timeout(m) => write!(f, "超时: {m}"),
            LoomError::Io(e) => write!(f, "IO 错误: {e}"),
            LoomError::Json(e) => write!(f, "JSON 错误: {e}"),
            LoomError::Toml(m) => write!(f, "TOML 错误: {m}"),
            LoomError::Db(m) => write!(f, "数据库错误: {m}"),
            LoomError::Internal(m) => write!(f, "内部错误: {m}"),
        }
    }
}

impl std::error::Error for LoomError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        match self {
            LoomError::Io(e) => Some(e),
            LoomError::Json(e) => Some(e),
            _ => None,
        }
    }
}

impl From<std::io::Error> for LoomError {
    fn from(e: std::io::Error) -> Self {
        LoomError::Io(e)
    }
}

impl From<serde_json::Error> for LoomError {
    fn from(e: serde_json::Error) -> Self {
        LoomError::Json(e)
    }
}

impl From<toml::de::Error> for LoomError {
    fn from(e: toml::de::Error) -> Self {
        LoomError::Toml(e.to_string())
    }
}
