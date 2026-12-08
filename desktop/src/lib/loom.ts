import { invoke } from "@tauri-apps/api/core";
import { listen, type UnlistenFn } from "@tauri-apps/api/event";

import type { CommandResult, ExitEvent, LineEvent } from "../types";
import type { Settings } from "./settings";

/**
 * The desktop shell is a thin wrapper over the `loom` binary. It never
 * re-implements a policy: every number on screen comes out of one of the
 * machine-readable contracts (`--json` / `--stream jsonl`).
 */
export const inTauri =
  typeof window !== "undefined" && "__TAURI_INTERNALS__" in window;

export interface InvokeOptions {
  json?: boolean;
  yes?: boolean;
  timeoutMs?: number;
}

/** Global flags, in the order clap expects: before the subcommand. */
export function globalArgs(s: Settings, opts: InvokeOptions = {}): string[] {
  const args: string[] = [];
  if (opts.json) args.push("--json");
  if (opts.yes) args.push("-y");
  if (s.repo.trim()) args.push("--repo", s.repo.trim());
  if (s.model.trim()) args.push("--model", s.model.trim());
  if (s.backend.trim()) args.push("--backend", s.backend.trim());
  if (s.backendUrl.trim()) args.push("--backend-url", s.backendUrl.trim());
  if (s.trust.trim()) args.push("--trust", s.trust.trim());
  if (s.budget.trim()) args.push("--budget", s.budget.trim());
  return args;
}

function guard(): void {
  if (!inTauri) {
    throw new Error(
      "桌面桥不可用：请用 `npm run tauri dev` 启动应用，而不是在浏览器里直接打开。",
    );
  }
}

/** One-shot command. Returns raw stdout/stderr plus the exit code. */
export async function runLoom(
  s: Settings,
  sub: string[],
  opts: InvokeOptions = {},
): Promise<CommandResult> {
  guard();
  if (!s.repo.trim()) {
    throw new Error("还没有选择仓库：先到「设置」里选择要操作的仓库。");
  }
  return invoke<CommandResult>("run_loom", {
    request: {
      repo: s.repo.trim(),
      bin: s.bin.trim() || null,
      args: [...globalArgs(s, opts), ...sub],
      env: null,
      timeout_ms: opts.timeoutMs ?? 180_000,
    },
  });
}

export async function startRun(
  s: Settings,
  sub: string[],
  runId: string,
): Promise<string> {
  guard();
  if (!s.repo.trim()) {
    throw new Error("还没有选择仓库：先到「设置」里选择要操作的仓库。");
  }
  return invoke<string>("start_run", {
    request: {
      repo: s.repo.trim(),
      bin: s.bin.trim() || null,
      args: [...globalArgs(s, { yes: true }), ...sub],
      env: null,
      run_id: runId,
    },
  });
}

export async function cancelRun(runId: string): Promise<void> {
  if (!inTauri) return;
  await invoke("cancel_run", { runId });
}

export async function detectLoom(s: Settings): Promise<string> {
  if (!inTauri) return "loom";
  return invoke<string>("detect_loom", {
    repo: s.repo.trim(),
    bin: s.bin.trim() || null,
  });
}

export async function appVersion(): Promise<string> {
  if (!inTauri) return "0.1.0";
  return invoke<string>("app_version");
}

export interface StreamHandlers {
  onLine: (line: LineEvent) => void;
  onExit: (exit: ExitEvent) => void;
}

/** Subscribe to the live bridge. Returns a promise of the unlisten pair. */
export async function subscribeStream(
  handlers: StreamHandlers,
): Promise<() => void> {
  if (!inTauri) return () => {};
  const unlisten: UnlistenFn[] = [];
  unlisten.push(
    await listen<LineEvent>("loom://line", (e) => handlers.onLine(e.payload)),
  );
  unlisten.push(
    await listen<ExitEvent>("loom://exit", (e) => handlers.onExit(e.payload)),
  );
  return () => unlisten.forEach((fn) => fn());
}

export function parseJson<T>(text: string): T {
  try {
    return JSON.parse(text) as T;
  } catch {
    throw new Error(
      `返回内容不是合法 JSON（前 120 字符）：${text.slice(0, 120)}`,
    );
  }
}

export function stderrSummary(result: CommandResult): string {
  const line = result.stderr
    .split("\n")
    .map((l) => l.trim())
    .filter(Boolean)
    .slice(-1)[0];
  return line ?? "";
}

/** Turn a failed one-shot into a readable error, keeping stdout visible. */
export function commandError(result: CommandResult, what: string): Error {
  const err = stderrSummary(result);
  const tail = err ? `：${err}` : "";
  return new Error(
    `${what}失败（退出码 ${result.code}）${tail}`.trim(),
  );
}
