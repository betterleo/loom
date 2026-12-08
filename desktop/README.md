# Loom Desktop

Tauri 2 + React + TypeScript 的薄壳。它不实现第二套策略，也不保存第二份状态：
页面上的每个数字都来自本地 `loom` 二进制的机器可读输出。

## 运行

```sh
npm install
npm run tauri dev     # Vite + 原生窗口
npm run tauri build   # 发布包（macOS: src-tauri/target/release/bundle）
npm run tauri build -- --debug   # 调试包，便于先验证
```

首次启动在「设置」里选择仓库；设置保存在本机 `localStorage`
（键名 `loom.desktop.settings.v2`），重启沿用。

## 数据来源

| 页面 | 命令 |
| --- | --- |
| 概览 | `doctor --json` |
| 执行 | `run --stream jsonl` / `resume --stream jsonl` |
| 会话 | `sessions list --json`、`sessions show <id> --json` |
| 成本 | `cost --all --json`、`cost --session <id> --json` |
| 设置 | `trust show --json`、`doctor --json`（测试连接） |

stdout 只承载 JSON / JSONL，stderr 是给人看的提示，前端两者分开处理。
执行页固定带 `-y`：点击「开始执行」即视为确认；中断发送 SIGINT，
让 CLI 自行取消、回滚并输出 `result`。

## 二进制解析

`设置 → LOOM 二进制` 留空时按顺序查找：

1. 设置里的显式路径（若填写）
2. `<仓库>/target/release/loom`
3. `<仓库>/target/debug/loom`
4. `PATH` 里的 `loom`

找不到时页面直接报错并给出实际查找范围，不会悄悄退回一个不可用的命令。

## 结构

```text
src/                 React 页面与桥接
  pages/             Overview / Run / Sessions / Cost / Settings
  lib/loom.ts        invoke 参数、流订阅、错误摘要
  lib/settings.ts    localStorage 设置
src-tauri/src/lib.rs run_loom / start_run / cancel_run / detect_loom
```

浏览器直接打开 Vite 地址不会工作（没有 Tauri 桥），界面会明确提示。
