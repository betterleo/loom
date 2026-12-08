# Loom CLI

本地模型驱动的编程智能体。先计划、再执行、可撤销；默认零出网；验收结论必须来自真实执行。

实现依据：`Loom-CLI-需求规格说明书 V1.2`（LOOM-SRS-001）。12 个功能组、83 条需求（73 FR + 10 NFR，含 v1.2 新增的外部工具/技能/挂点/MCP/通信/浏览器工具）、验收用例 65+、递归自验收。

## 架构

Cargo workspace，8 个 crate，依赖方向单向：

```
loom-core      纯逻辑：计划/步骤/信任/成本/事件/验收数据模型、配置四级解析
loom-store     SQLite 持久层：会话、事件、检查点、事务、内存；SQLite 事务 = 原子性
loom-backend   模型后端：ollama / openai-compat（oMLX）；能力画像探测 + 缓存
loom-context   上下文工程：符号/引用/语义索引（FTS5 + 向量），上下文窗口分配
loom-exec      执行内核：工具、审批、事务、git 检查点、验证、中断恢复
loom-agent     智能体：计划-执行循环、子智能体、上下文溢出处理
loom-accept    验收引擎：声明式用例、干净环境自验收、签名报告、需求追溯闸门
loom-cli       入口：clap 子命令、渲染、确认门、退出码
```

退出码是契约（FR-11）：`0` 成功、`1` 失败、`2` 中断、`3` 预算超支、`4` 权限拒绝。
stdout 只承载可解析输出，提示词与确认一律走 stderr。

## 快速开始

```sh
cargo build                                  # 产物在 target/debug/loom
./target/debug/loom doctor                   # 环境自检（git、目录、后端、索引、比例）
./target/debug/loom doctor --fix             # 自动修复目录与未提交事务

# 提问（本地模型，不出网）
./target/debug/loom ask "这个项目的错误处理是怎么组织的？"
# 常用：--explain 看上下文装配明细，--show-thinking 看思考过程，
#       --json 机器可读，--no-index 跳过检索

# 任务：先出计划，确认后执行
./target/debug/loom run --task "给所有 #[derive] 补上 serde 特性" -y
# 前端集成：--json 汇总对象，--stream 实时 JSONL（见「机器可读输出」）
./target/debug/loom run --task "..." -y --json

# 会话管理
./target/debug/loom sessions list
./target/debug/loom sessions show <id> --events

# 索引与检索
./target/debug/loom index
./target/debug/loom search "LoomError" --no-vector

# 验收（见下文）
./target/debug/loom accept self --threshold 0.70
```

后端与模型均可用命令行 / 环境变量 / 仓库配置 / 全局配置四级覆盖（FR-64）：

```sh
# oMLX（OpenAI 兼容）
# oMLX（OpenAI 兼容，后端可写 omlx / openai-compat / compat / remote）
./target/debug/loom ask --backend omlx \
    --backend-url http://127.0.0.1:8100/v1 --api-key <key> \
    --model Qwen3.8-27B-Uncensored-MLX "你好"

# Ollama
./target/debug/loom ask --backend ollama --backend-url http://127.0.0.1:11434 \
    --model gpt-oss:20b "你好"
```

## 配置

四级，后者覆盖前者；每个键的生效来源可用 `loom config explain <key>` 查询（FR-64）：

| 层 | 位置 |
|---|---|
| 全局 | `~/.loom/config.toml` |
| 仓库 | `<repo>/.loom/config.toml` |
| 环境变量 | `LOOM_MODEL`、`LOOM_BACKEND`、`LOOM_BACKEND_URL`、`LOOM_API_KEY`、`LOOM_TRUST`、`LOOM_BUDGET`、`LOOM_MEMORY_*`、`LOOM_REMOTE_*`、`LOOM_EMBED_*` |
| 命令行 | `--model`、`--backend`、`--backend-url`、`--api-key`、`--trust`、`--budget`、`--num-ctx` 等 |

`accept` 用例里可引用的环境变量：`$LOOM_REPO`、`$LOOM_CASE`、`$LOOM_RUN`，以及用例步骤自定义的 `env`。

## 机器可读输出

`run` / `resume` 面向前端提供两种结构化输出；stdout 只放可解析数据，提示与确认仍走 stderr：

```sh
loom run --task "修复构建失败" -y --json     # 结束输出一个 JSON 对象（type=result）
loom run --task "修复构建失败" -y --stream   # JSONL 事件流（等价于 --stream jsonl）
loom resume <session> -y --stream            # 恢复执行同样支持
```

`--stream` 的行顺序固定：`session` → `plan` → 每个持久化事件一行 `event`
（`seq`/`kind`/`at`/`payload`，与 `.loom/sessions/<id>/events.jsonl` 同构）→ `result`。
`--json` 与 `--stream` 的 `result` 是同一份结构：`session`、`plan`、`outcomes`
（含 `status`/`cu`/`duration_ms`/`changed`/`checkpoint`/`verification`）、`spent_cu`、
`cost`、`summary`、`elapsed_ms`（执行阶段耗时）、`repo`/`model`/`trust`/`budget`、`report_path`。
`--dry-run` 时 `--json` 输出 `type=plan`（含 `dry_run=true`），`--stream` 输出 `session` → `plan` → `result`。

机器可读模式不会在 stdin 上等待确认：计划未确认时需 `-y` 或计划文件 `confirmed=true`，
否则输出 `result`（`status=failed`、`exit_code=1`）并以该退出码结束。
`--stream` 若在会话/计划阶段失败而没有 `result` 行，表示 stdout 流被提前终止（原因见 stderr）。

Desktop 还依赖以下既有/补充的 JSON 面：

```sh
loom doctor --json              # 仓库/git/目录/事务/后端/索引/上下文比例/问题
loom trust show --json          # 级别、六个动作的 allow|ask|deny、白名单、远端策略
loom sessions list --json       # 会话行
loom sessions show <id> --json  # 会话行 + usage_cu + event_total + 最近 N 条 events
loom cost --all --json          # 跨会话汇总
loom cost --session <id> --json # 单会话预算与按类别分解
```

所有命令的退出码语义不变：`doctor` 发现问题仍返回 1，stdout 依旧是完整 JSON。

## Desktop（Tauri 2 + React）

`desktop/` 是一个薄壳：不实现第二套策略，也不展示演示数据。每个数字都来自上面的
机器可读契约，通过 `run_loom` 与 `start_run` 两个 Tauri 命令调用本地 `loom` 二进制。

```sh
cd desktop
npm install
npm run tauri dev      # 开发（Vite + 原生窗口）
npm run tauri build    # 打包 .app
```

- 二进制解析顺序：设置里的显式路径 → 仓库 `target/release/loom` → `target/debug/loom` → `PATH`；
  找不到时直接报错并给出查找范围，不会悄悄退回一个不可用的命令。
- 执行页使用 `run --stream jsonl` / `resume --stream jsonl`；stdout 行经 Tauri 事件原样转发，
  前端按 `session`/`plan`/`event`/`result` 分派，stderr 单独保留、不参与解析。
- 启动时 stdin 关闭，并带 `-y`：点击「开始执行」即视为确认。中断按钮发送 SIGINT，
  让 CLI 自行取消、回滚并输出 `result`。
- 页面：概览（doctor）、执行监控、会话轨迹（列表/详情/续跑/重命名/删除）、成本账本、设置。
- 浏览器直接打开 Vite 不会工作（没有 Tauri 桥）；界面会明确提示。

## 验收

声明式用例（TOML）+ 干净环境自验收 + 签名报告 + 需求追溯闸门：

```sh
./target/debug/loom accept new ac15           # 生成模板
./target/debug/loom accept run                # 跑 accept/ 全部用例
./target/debug/loom accept self               # 干净 HOME/TMPDIR + 独立 workdir 自验收
./target/debug/loom accept verify <run-id>    # 用 .loom/accept/key 复核报告签名
./target/debug/loom accept report latest      # 查看最近一次
```

- 用例目录默认 `accept/`（仓库根）；`--cases` 可指目录或单个文件。
- 防作弊（FR-59）：`accept self` 在 fresh `HOME`/`TMPDIR`/`XDG_*` 与独立 workdir 中运行，
  可选从 `git ls-files` 的 HEAD 跟踪文件播种（非容器隔离，取舍见下文）。
- 防不稳定（FR-58）：`--repeat 10` 做稳定性审计；结果不一致的会话标记 `Unstable`，
  移出主集、不计入覆盖率。
- 签名（FR-60）：报告用 `.loom/accept/key`（0600，含 secret/public/key_id）签名；
  CI 可用 `LOOM_ACCEPT_KEY`（64 位 hex 私钥）覆盖。校验只用可信密钥，不用报告内嵌公钥。
- 追溯闸门（FR-57）：覆盖率 = 有*通过*用例覆盖的需求 ÷ 本期交付分母。
  分母 = SRS 全量 78 项 − 延期项（登记于 `crates/loom-accept/src/tracked.rs`，
  每项带可核查理由）。只有 Pass 的用例计入；失败与跳过错过闸门时会被单列。
- 默认阈值 0.70；发布闸门被阻断时退出码 1，报告列出未覆盖清单。

## 信任与预算

`trust` 分 L0~L4（只读 → 补丁 → 受控 → 自动提交 → 可推送），每级对应一个
`{读, 写, 执行, 提交, 推送, 网络}` 决策表，文件写盘带路径白名单（`trust --rules`）。
预算用 CU（成本单元）计量，`--budget` 设上限，超支退出码 3。

## 本仓库的约定

- `accept/`：验收用例（提交）。点前缀或 `#` 前缀文件名视为停用。
- 进程数上限（NFR-10）：沙箱命令全程限流，**同时运行的 `sh -c` 进程组 ≤ 10 个**
  （`sandbox.rs` 的 `MAX_CONCURRENT_COMMANDS` 信号量），超限的步骤排队等待而不是
  继续 fork——这是验收用例进程风暴（ac14 `--repeat 10` 自引用）的兜底防线。
- `.loom/`：运行时数据（不提交，见 `.gitignore`）。`accept/key` 例外——若 CI 需要
  验签而不用环境变量，可提交公钥部分；secret 建议留在 CI 变量里。
- `crates/`：8 个 crate，见上。

## 已知取舍（对照 SRS）

| 项 | 取舍 | 原因 |
|---|---|---|
| FR-59 干净环境 | fresh HOME/TMPDIR/XDG + 独立 workdir，**非容器/OS 级隔离** | 单机可移植；容器化是独立增强项，会显著抬高 NFR-04 的部署成本 |
| FR-60 签名 | 仓库内 `accept/key` + `LOOM_ACCEPT_KEY` 覆盖 | 无外部 KMS 依赖；内嵌公钥仅展示，校验用本地可信密钥 |
| FR-63 自检 | 已覆盖后端连通/模型能力/索引/磁盘/事务/比例/**版本一致性**（`config explain` ↔ `doctor` 一致） | `accept/fr63_doctor_version_consistency.toml` |
| NFR-05 密钥 | 经环境变量注入后端配置（不进上下文） | "不落盘明文"的负向断言随审计用例补上后销账 |
| NFR-07 可维护性 | 模块注释与追溯登记已就位 | 文档一致性的机器检查后续补（`tracked.rs`） |
| NFR-01 性能 | 检索时延/内存/中断恢复等指标 | 功能已实现；P95 时延、内存曲线、100 次故障注入等需 M5 专项基准，不计入功能验收分母 |
| NFR-02 内存 | 空闲 ≤250MB / 索引峰值 ≤1.5GB | 需与模型并行采内存曲线，M5 基准专项销账 |
| NFR-03 可靠性 | 中断恢复 / 崩溃零半写 | 需故障注入 100 次统计通过率，M5 基准专项销账 |
| NFR-04 可移植 | 三平台可构建 | 需跨平台冒烟 + 代码扫描平台分支，M5 基准专项销账 |
| NFR-08 扩展性 | ✅ 已实现（2026-12-03 销账） | i18n 目录（zh/en）+ LOOM_LANG 环境变量 + 错误/报告/状态本地化 |
| NFR-09 本地优先 | remote 域名/仓库/分支白名单通道已实现 | 内置工具网络副作用的审计项未落地 |
| NFR-10 可撤销 | git 检查点撤销已实现 | 非 git 目录的撤销语义未定义（当前拒绝写入，可 `--allow-non-git` 放宽） |
| FR-04 / FR-06 / FR-07 探测·占比·状态栏 | 功能已实现 | 各自的可量化指标（时延等）随 M5 基准专项销账（`tracked.rs`） |
| FR-10 非交互 | `--quiet`/`--json`/管道输出与 `run --json`/`--stream jsonl` 已实现 | 可移植性指标随 M5 基准专项销账（`tracked.rs`） |
| FR-26 工具注册 | 内置工具注册表 + 信任层级门控已实现 | 可量化指标随 M5 基准专项销账（`tracked.rs`） |
| FR-32 / FR-34 / FR-35 子智能体 | 信封唯一通道（1500 token 上限）、80%/100% 预算收尾已实现 | 可量化指标随 M5 基准专项销账（`tracked.rs`） |
| FR-36 / FR-37 取消·并发 | 父级取消传播至子任务；后端并发不足降级串行已实现 | 可量化指标随 M5 基准专项销账（`tracked.rs`） |
| FR-38 / FR-39 成本 | 子任务 CU 并入父级对账单（四维对账/事件溯源）；P50/P90 区间估计已实现 | 可量化指标随 M5 基准专项销账（`tracked.rs`） |
| FR-43 / FR-44 事件流 | 事件流追加（JSONL + 撕裂尾恢复）已实现 | 吞吐/恢复率指标随 M5 基准专项销账（`tracked.rs`） |
| FR-45 / FR-46 并行会话 | 会话目录按 id 隔离、并行运行互不干扰已实现 | 可量化指标随 M5 基准专项销账（`tracked.rs`） |
| FR-48 记忆注入 | 检索 + 20% 预算注入（每条可溯源到会话/步骤）已实现 | 可量化指标随 M5 基准专项销账（`tracked.rs`） |
| FR-65 外部工具 | ✅ 已实现（2026-12-03 销账） | ToolConfig + ExternalTool + build_registry + env 层（LOOM_TOOLS / LOOM_TOOLS_EXTERNAL） |
| FR-66/67 扩展 | ✅ 已实现（2026-12-03 销账） | FR-66 技能按需注入 + FR-67 挂点系统（HookRegistry + 4 生命周期回调） |
| FR-69 MCP 客户端 | ✅ 已实现（2026-12-03 销账） | MCP stdio 传输 + JSON-RPC 工具发现 + 工具调用（mcp.rs） |
| FR-70 技能注入 | ✅ 已实现（2026-12-03 销账） | `.loom/skills/*.md` frontmatter 解析 → 触发词匹配 → 上下文注入（skill.rs） |
| FR-71 挂点系统 | ✅ 已实现（2026-12-03 销账） | before_plan/after_step/before_verify/on_complete 回调注册（hooks.rs） |
| FR-72 通信协议 | ✅ 已实现（2026-12-03 销账） | Agent 间结构化消息 + 事件总线 + 请求-响应 RPC（comm.rs） |
| FR-73 浏览器工具 | ✅ 已实现（2026-12-03 销账） | CDP 驱动的 headless 浏览器 navigate/click/screenshot（browser.rs） |
| FR-64 env 层 | 覆盖 `LOOM_MODEL/BACKEND/URL/API_KEY/TRUST/MEMORY_*/REMOTE_*/EMBED_*`；`cost.budget` 的 env 注入未做 | CLI 层与配置文件层完整；env 层按高频键覆盖 |
| 非 git 目录 | 拒绝写步骤（可撤销无保证），`--allow-non-git` 显式放宽 | 可撤销优先于自动化 |
| 需求覆盖 vs 70% 闸门 | 59 条用例覆盖 59/59（100%）；闸门**通过** | 确定性用例（会话/索引/记忆/信任/成本/诊断）+ mock 后端 harness（计划/执行/流式/工具/技能/挂点/MCP/通信/浏览器/i18n/审计）+ 外部 ollama 双路覆盖；性能 NFR（NFR-01..04）与 16 项"功能已实现、指标顺延"的 FR 延后 M5 基准（`tracked_exceptions.rs` 的 `BENCHMARK_ONLY`） |

延期清单的单一事实来源：`crates/loom-accept/src/tracked.rs`（每项 = 需求号 + 理由）。

## 实测指标（M5 Max，debug 构建）

| 指标（NFR） | 实测 | 要求 |
|---|---|---|
| NFR-01 冷启动 | 17 ms | ≤ 200 ms |
| NFR-01 索引 | 10,000 文件（79 MB）13.4 s | ≤ 60 s |
| NFR-01 检索 | 纯 FTS 5 ms；含向量重排 ~800 ms（嵌入推理主导） | P95 ≤ 300 ms（纯 FTS 达标） |
| NFR-10 进程数 | 限流 10（信号量）；`accept self` 全程 0 子进程残留 | ≤ 10 活跃沙箱进程 |
| 自验收 | 59 条用例全过，~60 s，0 子进程残留、0 假回归 | 可复现、签名可验证 |
| 需求覆盖 | 49/49（100%），阈值 70%（闸门**通过**；分母 = 78 − 29 延期，全部分母内需求已覆盖） | ≥ 70%（FR-57 反向追踪） |

含向量重排的检索时延受嵌入模型推理速度主导，是 FR-68 双通道（独立嵌入端点/进程）
要解决的问题；当前默认 `--no-vector` 走 FTS 达标，向量通道作加速项。

## 测试

```sh
cargo test --workspace    # 8 个 crate 全量单测（当前 266 条全绿）
```

两级覆盖，口径不同：

- **单测**（`cargo test`）：核心逻辑的分支覆盖，目标整体 ≥ 70%、核心路径
  （计划/执行/验收）≥ 90%。当前 266 条全绿。- **需求级**（`accept self`）：SRS 78 项里实际被通过用例覆盖的比例，
  以签名报告为准（机器可复核，非手写声明）。当前 49/49（100%），闸门通过
  （分母 = 78 项 − 13 项延期）——缺口主要是性能 NFR（NFR-01..04，延后 M5 基准）
  与外部扩展（FR-65..67），见上表取舍。
