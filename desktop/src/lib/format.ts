/** Formatting helpers. Pure functions; no colours here, tone mapping is next door. */

export function shortId(id: string, n = 12): string {
  if (!id) return "—";
  const stripped = id.replace(/^ses[_-]?/, "");
  return stripped.length <= n ? stripped : stripped.slice(0, n);
}

export function fmtCu(cu: number | null | undefined): string {
  if (cu === null || cu === undefined) return "—";
  const n = typeof cu === "number" ? cu : Number(cu);
  if (!Number.isFinite(n)) return "—";
  if (n === 0) return "0 CU";
  if (n < 1) return `${n.toFixed(3)} CU`;
  return `${n.toFixed(2)} CU`;
}

/**
 * `cost --json` historically emitted `by_kind` as `[[kind, cu], …]` while
 * `--all` emitted an object. Accept both so an older binary still renders.
 */
export function kindEntries(byKind: unknown): [string, number][] {
  if (Array.isArray(byKind)) {
    return byKind
      .filter((e): e is [string, number] => Array.isArray(e) && e.length >= 2)
      .map(([k, v]) => [String(k), Number(v) || 0]);
  }
  if (byKind && typeof byKind === "object") {
    return Object.entries(byKind as Record<string, unknown>).map(([k, v]) => [
      k,
      Number(v) || 0,
    ]);
  }
  return [];
}

export function fmtBytes(bytes: number): string {
  if (!bytes) return "0 B";
  const units = ["B", "KB", "MB", "GB"];
  let value = bytes;
  let i = 0;
  while (value >= 1024 && i < units.length - 1) {
    value /= 1024;
    i += 1;
  }
  return `${value.toFixed(i === 0 ? 0 : 1)} ${units[i]}`;
}

export function fmtDuration(ms: number | null | undefined): string {
  if (ms === null || ms === undefined || Number.isNaN(ms)) return "—";
  if (ms < 1000) return `${Math.max(0, Math.round(ms))} ms`;
  const s = ms / 1000;
  if (s < 60) return `${s.toFixed(1)} s`;
  const m = Math.floor(s / 60);
  const rest = Math.floor(s % 60);
  return `${m}m ${rest.toString().padStart(2, "0")}s`;
}

export function fmtClock(iso: string): string {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  return d.toLocaleTimeString("zh-CN", {
    hour12: false,
    hour: "2-digit",
    minute: "2-digit",
    second: "2-digit",
  });
}

export function fmtDateTime(iso: string): string {
  if (!iso) return "—";
  const d = new Date(iso);
  if (Number.isNaN(d.getTime())) return iso;
  const pad = (n: number) => n.toString().padStart(2, "0");
  return `${d.getFullYear()}-${pad(d.getMonth() + 1)}-${pad(d.getDate())} ${pad(
    d.getHours(),
  )}:${pad(d.getMinutes())}`;
}

export function timeAgo(iso: string): string {
  if (!iso) return "—";
  const then = new Date(iso).getTime();
  if (Number.isNaN(then)) return iso;
  const diff = Date.now() - then;
  if (diff < 60_000) return "刚刚";
  if (diff < 3_600_000) return `${Math.floor(diff / 60_000)} 分钟前`;
  if (diff < 86_400_000) return `${Math.floor(diff / 3_600_000)} 小时前`;
  if (diff < 30 * 86_400_000) return `${Math.floor(diff / 86_400_000)} 天前`;
  return fmtDateTime(iso);
}

export type Tone = "ok" | "warn" | "bad" | "info" | "muted" | "accent";

export function statusTone(status: string | null | undefined): Tone {
  switch ((status ?? "").toLowerCase()) {
    case "completed":
    case "ok":
    case "success":
    case "passed":
    case "done":
      return "ok";
    case "running":
    case "active":
    case "started":
      return "accent";
    case "verify_failed":
    case "failed":
    case "error":
    case "denied":
      return "bad";
    case "budget_stopped":
    case "interrupted":
    case "cancelled":
    case "partial":
      return "warn";
    default:
      return "muted";
  }
}

const STATUS_LABELS: Record<string, string> = {
  completed: "完成",
  running: "进行中",
  active: "活跃",
  started: "已开始",
  verify_failed: "验证失败",
  failed: "失败",
  error: "错误",
  denied: "被拒绝",
  budget_stopped: "预算停止",
  interrupted: "已中断",
  cancelled: "已取消",
  partial: "部分完成",
  pending: "等待",
  ok: "正常",
};

export function statusLabel(status: string): string {
  return STATUS_LABELS[status] ?? status ?? "—";
}

/** Map an event kind to a glyph + short label for the timeline. */
export function eventMeta(kind: string): { glyph: string; label: string } {
  switch (kind) {
    case "session.start":
      return { glyph: "◍", label: "会话开始" };
    case "context.assembled":
      return { glyph: "▤", label: "上下文装配" };
    case "plan.created":
      return { glyph: "◇", label: "计划生成" };
    case "step.start":
      return { glyph: "▶", label: "步骤开始" };
    case "step.end":
      return { glyph: "■", label: "步骤结束" };
    case "tool.call":
      return { glyph: "⚙", label: "调用工具" };
    case "tool.result":
      return { glyph: "↳", label: "工具结果" };
    case "verify.run":
      return { glyph: "✓", label: "运行验证" };
    case "checkpoint":
      return { glyph: "⛁", label: "检查点" };
    case "interrupt":
      return { glyph: "✕", label: "中断" };
    case "resume":
      return { glyph: "↻", label: "续跑" };
    case "cost.update":
      return { glyph: "◔", label: "成本" };
    case "accept.run":
      return { glyph: "◎", label: "验收开始" };
    case "accept.result":
      return { glyph: "◉", label: "验收结果" };
    case "session.end":
      return { glyph: "◌", label: "会话结束" };
    default:
      return { glyph: "·", label: kind };
  }
}

export function kindTone(kind: string): Tone {
  if (kind.startsWith("step.")) return "info";
  if (kind.startsWith("tool.")) return "accent";
  if (kind.startsWith("verify.")) return "warn";
  if (kind.startsWith("accept.")) return "info";
  if (kind === "interrupt") return "bad";
  if (kind === "session.end") return "muted";
  return "muted";
}

/** One-line summary of an event payload, for dense timelines. */
export function eventSummary(kind: string, payload: unknown): string {
  const p = (payload ?? {}) as Record<string, unknown>;
  const str = (key: string): string => {
    const v = p[key];
    if (v === null || v === undefined) return "";
    if (typeof v === "string") return v;
    if (typeof v === "number" || typeof v === "boolean") return String(v);
    return JSON.stringify(v);
  };
  switch (kind) {
    case "step.start":
      return [str("step_id"), str("goal")].filter(Boolean).join(" · ");
    case "step.end": {
      const status = str("status");
      return [str("step_id"), statusLabel(status), str("seconds") ? `${str("seconds")}s` : ""]
        .filter(Boolean)
        .join(" · ");
    }
    case "tool.call":
      return [str("name"), truncate(str("args"), 100)].filter(Boolean).join(" ");
    case "tool.result":
      return [str("name"), str("status"), truncate(str("summary"), 100)]
        .filter(Boolean)
        .join(" · ");
    case "verify.run":
      return [str("command"), `exit ${str("exit")}`].filter(Boolean).join(" · ");
    case "plan.created": {
      const steps = p.steps;
      return typeof steps === "number" ? `${steps} 个步骤` : "";
    }
    case "cost.update":
      return [
        typeof p.delta === "number" ? `本次 ${fmtCu(p.delta)}` : "",
        typeof p.total === "number" ? `已用 ${fmtCu(p.total)}` : "",
        typeof p.remaining === "number" ? `剩余 ${fmtCu(p.remaining)}` : "",
      ]
        .filter(Boolean)
        .join(" · ");
    default: {
      const parts: string[] = [];
      for (const [k, v] of Object.entries(p)) {
        if (parts.length >= 3) break;
        if (typeof v === "string" || typeof v === "number" || typeof v === "boolean") {
          parts.push(`${k}=${String(v)}`);
        }
      }
      return parts.join(" · ");
    }
  }
}

export function truncate(text: string, n: number): string {
  if (!text) return "";
  return text.length <= n ? text : `${text.slice(0, n)}…`;
}

export function sum(values: number[]): number {
  return values.reduce((a, b) => a + b, 0);
}
