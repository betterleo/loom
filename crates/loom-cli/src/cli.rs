//! Command-line surface. Everything here is parsing and help text; behaviour
//! lives in [`crate::cmds`].

use std::path::PathBuf;

use clap::{Args, Parser, Subcommand};

use crate::ctx::Options;

#[derive(Debug, Parser)]
#[command(
    name = "loom",
    version,
    about = "Loom — 本地模型驱动的编程智能体",
    long_about = "先计划、再执行、可撤销。默认零出网，写盘前有检查点，验收结论必须来自真实执行。",
    propagate_version = true
)]
pub struct Cli {
    /// 仓库目录（默认从当前目录向上查找 .git/.loom）
    #[arg(long, global = true, value_name = "DIR", env = "LOOM_REPO")]
    pub repo: Option<PathBuf>,
    /// 模型名，覆盖配置文件
    #[arg(long, global = true, env = "LOOM_MODEL")]
    pub model: Option<String>,
    /// 后端：ollama | openai-compat
    #[arg(long, global = true, env = "LOOM_BACKEND")]
    pub backend: Option<String>,
    /// 后端地址，例如 http://127.0.0.1:8100/v1
    #[arg(long, global = true, env = "LOOM_BACKEND_URL")]
    pub backend_url: Option<String>,
    /// API key（oMLX 需要）；也可用 LOOM_API_KEY
    #[arg(long, global = true, env = "LOOM_API_KEY", hide_env_values = true)]
    pub api_key: Option<String>,
    /// 信任级别 L0..L4
    #[arg(long, global = true, env = "LOOM_TRUST")]
    pub trust: Option<String>,
    /// 成本预算（CU）
    #[arg(long, global = true)]
    pub budget: Option<f64>,
    /// 上下文窗口（token）；默认取能力画像或 32768
    #[arg(long, global = true)]
    pub num_ctx: Option<u32>,
    /// 机器可读输出
    #[arg(long, global = true)]
    pub json: bool,
    /// 不做任何确认（CI 用；权限拒绝仍会生效）
    #[arg(short = 'y', long, global = true)]
    pub yes: bool,
    /// 只输出结果，不输出成本/提示
    #[arg(short, long, global = true)]
    pub quiet: bool,

    #[command(subcommand)]
    pub cmd: Cmd,
}

impl Cli {
    pub fn options(&self) -> Options {
        Options {
            repo: self.repo.clone(),
            model: self.model.clone(),
            backend: self.backend.clone(),
            backend_url: self.backend_url.clone(),
            api_key: self.api_key.clone(),
            trust: self.trust.clone(),
            budget: self.budget,
            num_ctx: self.num_ctx,
            json: self.json,
            quiet: self.quiet,
            yes: self.yes,
        }
    }
}

#[derive(Debug, Subcommand)]
pub enum Cmd {
    /// 带检索提问，不修改文件
    Ask(AskArgs),
    /// 生成计划并展示成本，确认后保存
    Plan(PlanArgs),
    /// 执行计划（可先由任务生成）
    Run(RunArgs),
    /// 从最近检查点续跑会话
    Resume(ResumeArgs),
    /// 列出/查看/删除会话
    Sessions(SessionsArgs),
    /// 建立或刷新代码索引
    Index(IndexArgs),
    /// 检索代码，不调用生成模型
    Search(SearchArgs),
    /// 管理三层记忆
    Memory(MemoryArgs),
    /// 查看或设置信任级别
    Trust(TrustArgs),
    /// 查看成本分解
    Cost(CostArgs),
    /// 验收：运行用例、自验收、校验签名
    Accept(AcceptArgs),
    /// 环境诊断
    Doctor(DoctorArgs),
    /// 查看生效配置及来源
    Config(ConfigArgs),
}

#[derive(Debug, Args)]
pub struct AskArgs {
    /// 问题
    #[arg(required = true, num_args = 1..)]
    pub task: Vec<String>,
    /// 不检索索引
    #[arg(long)]
    pub no_index: bool,
    /// 显示模型思考过程
    #[arg(long)]
    pub show_thinking: bool,
    /// 显示上下文装配明细
    #[arg(long)]
    pub explain: bool,
    /// 复用已有会话
    #[arg(long)]
    pub session: Option<String>,
}

#[derive(Debug, Args)]
pub struct PlanArgs {
    /// 任务描述
    #[arg(required = true, num_args = 1..)]
    pub task: Vec<String>,
    /// 计划输出路径（默认 .loom/plans/<id>.json）
    #[arg(long)]
    pub out: Option<PathBuf>,
}

#[derive(Debug, Args)]
pub struct RunArgs {
    /// 任务描述（不给 --plan 时先生成计划）
    #[arg(num_args = 0..)]
    pub task: Vec<String>,
    /// 已确认的计划文件
    #[arg(long)]
    pub plan: Option<PathBuf>,
    /// 只展示将要执行的步骤
    #[arg(long)]
    pub dry_run: bool,
    /// 非 git 目录也允许写入（放弃检查点，风险自负）
    #[arg(long)]
    pub allow_non_git: bool,
    /// 复用已有会话
    #[arg(long)]
    pub session: Option<String>,
    /// 流式输出执行事件（JSONL，每行一个对象）；可写 `--stream jsonl`
    #[arg(
        long,
        value_name = "FORMAT",
        num_args = 0..=1,
        default_missing_value = "jsonl",
        value_parser = ["jsonl"]
    )]
    pub stream: Option<String>,
}

#[derive(Debug, Args)]
pub struct ResumeArgs {
    /// 会话 id
    pub session: String,
    /// 显式指定计划文件（默认取会话保存的计划）
    #[arg(long)]
    pub plan: Option<PathBuf>,
    #[arg(long)]
    pub dry_run: bool,
    #[arg(long)]
    pub allow_non_git: bool,
    /// 流式输出执行事件（JSONL，每行一个对象）
    #[arg(
        long,
        value_name = "FORMAT",
        num_args = 0..=1,
        default_missing_value = "jsonl",
        value_parser = ["jsonl"]
    )]
    pub stream: Option<String>,
}

#[derive(Debug, Args)]
pub struct SessionsArgs {
    #[command(subcommand)]
    pub cmd: Option<SessionsCmd>,
}

#[derive(Debug, Subcommand)]
pub enum SessionsCmd {
    /// 列出会话（默认）
    List {
        /// 包含其它仓库的会话
        #[arg(long)]
        all: bool,
    },
    /// 查看会话详情
    Show {
        id: String,
        /// 同时打印最近 N 条事件
        #[arg(long, default_value_t = 20)]
        events: usize,
    },
    /// 删除会话及其轨迹
    Delete { id: String },
    /// 重命名会话
    Rename { id: String, name: String },
}

#[derive(Debug, Args)]
pub struct IndexArgs {
    /// 清空后重建
    #[arg(long)]
    pub full: bool,
    /// 只打印索引统计
    #[arg(long)]
    pub stats: bool,
}

#[derive(Debug, Args)]
pub struct SearchArgs {
    #[arg(required = true, num_args = 1..)]
    pub query: Vec<String>,
    #[arg(long, default_value_t = 10)]
    pub limit: usize,
    /// 不做向量重排
    #[arg(long)]
    pub no_vector: bool,
}

#[derive(Debug, Args)]
pub struct MemoryArgs {
    #[command(subcommand)]
    pub cmd: MemoryCmd,
}

#[derive(Debug, Subcommand)]
pub enum MemoryCmd {
    /// 列出记忆
    List {
        #[arg(long)]
        scope: Option<String>,
        #[arg(long)]
        all_repos: bool,
    },
    /// 写入一条记忆
    Add {
        #[arg(required = true, num_args = 1..)]
        content: Vec<String>,
        #[arg(long, default_value = "project")]
        scope: String,
        #[arg(long = "tag")]
        tags: Vec<String>,
    },
    /// 删除一条记忆
    Forget { id: String },
    /// 清空某一作用域
    Purge {
        #[arg(long, default_value = "project")]
        scope: String,
        #[arg(long)]
        force: bool,
    },
}

#[derive(Debug, Args)]
pub struct TrustArgs {
    #[command(subcommand)]
    pub cmd: Option<TrustCmd>,
}

#[derive(Debug, Subcommand)]
pub enum TrustCmd {
    /// 显示当前权限（默认）
    Show,
    /// 设置信任级别并写入仓库配置
    Set { level: String },
    /// 解释某个配置项的来源
    Explain { key: Option<String> },
}

#[derive(Debug, Args)]
pub struct CostArgs {
    /// 指定会话
    #[arg(long)]
    pub session: Option<String>,
    /// 汇总所有会话
    #[arg(long)]
    pub all: bool,
}

#[derive(Debug, Args)]
pub struct AcceptArgs {
    #[command(subcommand)]
    pub cmd: AcceptCmd,
}

#[derive(Debug, Subcommand)]
pub enum AcceptCmd {
    /// 运行验收用例（不使用干净 HOME）
    Run {
        #[arg(long, default_value = "accept")]
        cases: PathBuf,
        /// 每个用例重复执行次数；>1 用于不稳定检测
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        #[arg(long)]
        fail_fast: bool,
        /// 保留隔离工作目录便于排查
        #[arg(long)]
        keep_workdirs: bool,
    },
    /// 干净环境自验收：一条命令产出完整报告
    #[command(name = "self")]
    SelfCheck {
        #[arg(long, default_value = "accept")]
        cases: PathBuf,
        /// 覆盖率闸门（0..1）
        #[arg(long, default_value_t = 0.70)]
        threshold: f64,
        #[arg(long, default_value_t = 1)]
        repeat: u32,
        #[arg(long)]
        fail_fast: bool,
        #[arg(long)]
        keep_workdirs: bool,
    },
    /// 校验报告签名（默认校验最新报告）
    Verify { path: Option<PathBuf> },
    /// 显示需求覆盖与发布闸门
    Coverage {
        path: Option<PathBuf>,
        #[arg(long, default_value_t = 0.70)]
        threshold: f64,
    },
    /// 机器可读的运行摘要（每用例状态/退出码/覆盖行）；自验收用例可用
    Summary {
        path: Option<PathBuf>,
        /// 覆盖闸门（0..1）
        #[arg(long, default_value_t = 0.70)]
        threshold: f64,
    },
    /// 显示验收签名密钥指纹
    Key,
    /// 新建一个用例文件
    New {
        id: String,
        #[arg(long = "require")]
        requirements: Vec<String>,
        #[arg(long, default_value = "accept")]
        dir: PathBuf,
    },
}

#[derive(Debug, Args)]
pub struct DoctorArgs {
    /// 创建缺失目录、回滚未提交事务
    #[arg(long)]
    pub fix: bool,
    /// 不访问后端
    #[arg(long)]
    pub offline: bool,
}

#[derive(Debug, Args)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub cmd: ConfigCmd,
}

#[derive(Debug, Subcommand)]
pub enum ConfigCmd {
    /// 显示全部生效配置
    Show,
    /// 解释单个配置项的生效来源
    Explain { key: String },
}
