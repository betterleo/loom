import { useCallback, useEffect, useMemo, useRef, useState } from "react";

import type {
  LoomEvent,
  RunResult,
  StreamPlan,
  StreamSession,
} from "../types";
import { cancelRun, startRun, subscribeStream } from "../lib/loom";
import {
  eventMeta,
  eventSummary,
  fmtClock,
  fmtCu,
  fmtDuration,
  kindTone,
  shortId,
  statusLabel,
  statusTone,
  truncate,
} from "../lib/format";
import type { Settings } from "../lib/settings";
import { Button, Card, Empty, KV, Notice, Pill, Stat } from "../components/ui";
import {
  IconAlert,
  IconArrowRight,
  IconPlay,
  IconRefresh,
  IconStop,
  IconX,
} from "../components/icons";

type Phase = "idle" | "running" | "done";
type Mode = "task" | "plan" | "resume";
type Filter = "all" | "step" | "tool" | "verify";

interface Note {
  id: number;
  text: string;
}

interface RawLine {
  id: number;
  text: string;
}

const MAX_EVENTS = 1500;
const MAX_NOTES = 120;

function uid(): string {
  if (typeof crypto !== "undefined" && "randomUUID" in crypto) {
    return crypto.randomUUID();
  }
  return `run-${Date.now()}-${Math.random().toString(16).slice(2)}`;
}

export default function Run({
  settings,
  initialResume,
  onConsumedResume,
  onOpenSession,
}: {
  settings: Settings;
  initialResume: string | null;
  onConsumedResume: () => void;
  onOpenSession: (id: string) => void;
}) {
  const [mode, setMode] = useState<Mode>("task");
  const [task, setTask] = useState("");
  const [planPath, setPlanPath] = useState("");
  const [resumeId, setResumeId] = useState("");
  const [dryRun, setDryRun] = useState(false);
  const [allowNonGit, setAllowNonGit] = useState(false);

  const [phase, setPhase] = useState<Phase>("idle");
  const [error, setError] = useState<string | null>(null);

  const [session, setSession] = useState<StreamSession | null>(null);
  const [plan, setPlan] = useState<StreamPlan | null>(null);
  const [events, setEvents] = useState<LoomEvent[]>([]);
  const [notes, setNotes] = useState<Note[]>([]);
  const [raw, setRaw] = useState<RawLine[]>([]);
  const [result, setResult] = useState<RunResult | null>(null);

  const [startedAt, setStartedAt] = useState<number | null>(null);
  const [endedAt, setEndedAt] = useState<number | null>(null);
  const [now, setNow] = useState(Date.now());
  const [exitCode, setExitCode] = useState<number | null>(null);

  const [filter, setFilter] = useState<Filter>("all");
  const [openSeq, setOpenSeq] = useState<number | null>(null);

  const runIdRef = useRef<string | null>(null);
  const stickRef = useRef(true);
  const streamRef = useRef<HTMLDivElement | null>(null);
  const noteSeq = useRef(0);
  const rawSeq = useRef(0);

  useEffect(() => {
    if (initialResume) {
      setMode("resume");
      setResumeId(initialResume);
      onConsumedResume();
    }
  }, [initialResume, onConsumedResume]);

  const handleLine = useCallback((stream: string, line: string) => {
    if (stream === "stderr") {
      const text = line.trimEnd();
      if (!text.trim()) return;
      setNotes((prev) => {
        const next = [...prev, { id: ++noteSeq.current, text }];
        return next.length > MAX_NOTES ? next.slice(-MAX_NOTES) : next;
      });
      return;
    }

    const trimmed = line.trim();
    if (!trimmed) return;

    let payload: unknown;
    try {
      payload = JSON.parse(trimmed);
    } catch {
      setRaw((prev) => {
        const next = [...prev, { id: ++rawSeq.current, text: trimmed }];
        return next.length > MAX_NOTES ? next.slice(-MAX_NOTES) : next;
      });
      return;
    }

    const obj = payload as Record<string, unknown>;
    switch (obj.type) {
      case "session":
        setSession(obj as unknown as StreamSession);
        break;
      case "plan":
        setPlan(obj as unknown as StreamPlan);
        break;
      case "event":
        setEvents((prev) => {
          const next = [...prev, obj as unknown as LoomEvent];
          return next.length > MAX_EVENTS ? next.slice(-MAX_EVENTS) : next;
        });
        break;
      case "result":
        setResult(obj as unknown as RunResult);
        break;
      default:
        setRaw((prev) => {
          const next = [...prev, { id: ++rawSeq.current, text: trimmed }];
          return next.length > MAX_NOTES ? next.slice(-MAX_NOTES) : next;
        });
    }
  }, []);

  // One subscription for the lifetime of the page; runs are filtered by id.
  useEffect(() => {
    let dispose: (() => void) | undefined;
    let cancelled = false;
    subscribeStream({
      onLine: (l) => {
        if (l.run_id !== runIdRef.current) return;
        handleLine(l.stream, l.line);
      },
      onExit: (e) => {
        if (e.run_id !== runIdRef.current) return;
        setExitCode(e.code);
        setEndedAt(Date.now());
        setPhase("done");
      },
    })
      .then((d) => {
        if (cancelled) d();
        else dispose = d;
      })
      .catch((e) => setError(e instanceof Error ? e.message : String(e)));
    return () => {
      cancelled = true;
      dispose?.();
    };
  }, [handleLine]);

  useEffect(() => {
    if (phase !== "running") return;
    const timer = setInterval(() => setNow(Date.now()), 250);
    return () => clearInterval(timer);
  }, [phase]);

  const filtered = useMemo(() => {
    if (filter === "all") return events;
    return events.filter((e) => {
      if (filter === "step") return e.kind.startsWith("step.") || e.kind === "plan.created";
      if (filter === "tool") return e.kind.startsWith("tool.");
      return e.kind.startsWith("verify.") || e.kind === "checkpoint";
    });
  }, [events, filter]);

  useEffect(() => {
    const el = streamRef.current;
    if (el && stickRef.current) el.scrollTop = el.scrollHeight;
  }, [filtered.length]);

  const steps = useMemo(() => {
    const base =
      plan?.plan.steps.map((s) => ({
        id: s.id,
        goal: s.goal,
        writes: s.writes,
        estimated_cu: s.estimated_cu,
        verify: s.verify,
        status: "pending" as string,
        seconds: null as number | null,
      })) ?? [];

    const index = new Map(base.map((s) => [s.id, s]));
    for (const ev of events) {
      const stepId = String(ev.payload?.step_id ?? "");
      const step = index.get(stepId);
      if (!step) continue;
      if (ev.kind === "step.start") step.status = "running";
      if (ev.kind === "step.end") {
        step.status = String(ev.payload?.status ?? "completed");
        const secs = ev.payload?.seconds;
        if (typeof secs === "number") step.seconds = secs;
      }
    }
    for (const o of result?.outcomes ?? []) {
      const step = index.get(o.step_id);
      if (step) {
        step.status = o.status;
      }
    }
    return base;
  }, [plan, events, result]);

  const spent = useMemo(() => {
    if (result?.spent_cu !== undefined) return result.spent_cu;
    let total = 0;
    for (const ev of events) {
      if (ev.kind === "cost.update" && typeof ev.payload?.total === "number") {
        total = ev.payload.total as number;
      }
    }
    return total;
  }, [events, result]);

  const elapsed = useMemo(() => {
    if (result?.elapsed_ms !== undefined) return result.elapsed_ms;
    if (!startedAt) return null;
    const end = endedAt ?? now;
    return end - startedAt;
  }, [result, startedAt, endedAt, now]);

  const live = phase === "running";

  const reset = () => {
    setSession(null);
    setPlan(null);
    setEvents([]);
    setNotes([]);
    setRaw([]);
    setResult(null);
    setError(null);
    setExitCode(null);
    setStartedAt(null);
    setEndedAt(null);
    setOpenSeq(null);
    stickRef.current = true;
  };

  const begin = async () => {
    const trimmedTask = task.trim();
    if (mode === "task" && !trimmedTask) {
      setError("先写一句任务描述，例如「修复构建失败」。");
      return;
    }
    if (mode === "plan" && !planPath.trim()) {
      setError("填写计划文件路径，或改用「新任务」。");
      return;
    }
    if (mode === "resume" && !resumeId.trim()) {
      setError("填写要续跑的会话 id。");
      return;
    }

    reset();
    const id = uid();
    runIdRef.current = id;
    setStartedAt(Date.now());
    setPhase("running");

    const flags: string[] = ["--stream", "jsonl"];
    if (dryRun) flags.push("--dry-run");
    if (allowNonGit) flags.push("--allow-non-git");

    let sub: string[];
    if (mode === "task") {
      sub = ["run", ...flags, trimmedTask];
    } else if (mode === "plan") {
      sub = ["run", ...flags, "--plan", planPath.trim()];
    } else {
      sub = ["resume", resumeId.trim(), "--stream", "jsonl"];
      if (dryRun) sub.push("--dry-run");
      if (allowNonGit) sub.push("--allow-non-git");
    }

    try {
      await startRun(settings, sub, id);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
      setPhase("idle");
      setEndedAt(Date.now());
    }
  };

  const stop = async () => {
    if (!runIdRef.current) return;
    try {
      await cancelRun(runIdRef.current);
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    }
  };

  const costKinds = useMemo(() => {
    const totals = new Map<string, number>();
    for (const entry of result?.cost?.entries ?? []) {
      totals.set(entry.kind, (totals.get(entry.kind) ?? 0) + entry.cu);
    }
    return [...totals.entries()].sort((a, b) => b[1] - a[1]);
  }, [result]);

  if (!settings.repo.trim()) {
    return (
      <div className="page">
        <header className="page-head">
          <div>
            <p className="eyebrow">执行</p>
            <h1>执行监控</h1>
          </div>
        </header>
        <Card>
          <Empty
            icon={<IconPlay size={26} />}
            title="先选择仓库"
            hint="执行需要一个真实仓库来建检查点。到「设置」里指定。"
          />
        </Card>
      </div>
    );
  }

  return (
    <div className="page run-page">
      <header className="page-head">
        <div>
          <p className="eyebrow">执行</p>
          <h1>执行监控</h1>
          <p className="page-sub">
            计划 → 步骤 → 验证，事件按落盘顺序实时回放；stdout 只走 JSONL。
          </p>
        </div>
        <div className="head-actions">
          {live ? (
            <Button variant="danger" icon={<IconStop size={14} />} onClick={stop}>
              中断
            </Button>
          ) : (
            <Button
              variant="primary"
              icon={<IconPlay size={14} />}
              onClick={begin}
              disabled={mode === "task" ? !task.trim() : false}
            >
              {dryRun ? "试运行" : "开始执行"}
            </Button>
          )}
        </div>
      </header>

      {error && (
        <Notice tone="bad" title="无法开始">
          {error}
        </Notice>
      )}

      <div className="run-grid">
        <div className="run-left">
          <Card title="任务" subtitle="以 -y 运行：点击即视为确认计划">
            <div className="segmented">
              {(
                [
                  ["task", "新任务"],
                  ["plan", "计划文件"],
                  ["resume", "续跑会话"],
                ] as const
              ).map(([value, label]) => (
                <button
                  key={value}
                  className={`seg${mode === value ? " seg-on" : ""}`}
                  onClick={() => setMode(value)}
                  disabled={live}
                >
                  {label}
                </button>
              ))}
            </div>

            {mode === "task" && (
              <textarea
                className="textarea"
                rows={4}
                placeholder="例如：修复 cargo test 的失败，并补齐回归测试"
                value={task}
                onChange={(e) => setTask(e.target.value)}
                disabled={live}
              />
            )}
            {mode === "plan" && (
              <div className="field">
                <label className="field-label">计划文件</label>
                <input
                  className="input mono"
                  placeholder=".loom/plans/plan-xxx.json"
                  value={planPath}
                  onChange={(e) => setPlanPath(e.target.value)}
                  disabled={live}
                />
                <p className="field-hint">
                  计划需 <code>confirmed=true</code>，或保持 -y 自动确认。
                </p>
              </div>
            )}
            {mode === "resume" && (
              <div className="field">
                <label className="field-label">会话 id</label>
                <input
                  className="input mono"
                  placeholder="ses-…"
                  value={resumeId}
                  onChange={(e) => setResumeId(e.target.value)}
                  disabled={live}
                />
                <p className="field-hint">从最近检查点继续，不会重复已完成的步骤。</p>
              </div>
            )}

            <div className="toggles">
              <label className="check">
                <input
                  type="checkbox"
                  checked={dryRun}
                  onChange={(e) => setDryRun(e.target.checked)}
                  disabled={live}
                />
                <span>试运行（只生成计划，不落盘）</span>
              </label>
              <label className="check">
                <input
                  type="checkbox"
                  checked={allowNonGit}
                  onChange={(e) => setAllowNonGit(e.target.checked)}
                  disabled={live}
                />
                <span>允许非 git 仓库（放弃检查点）</span>
              </label>
            </div>

            {allowNonGit && (
              <Notice tone="warn">
                放宽后写步骤无法回滚。只在一次性目录里这样做。
              </Notice>
            )}
          </Card>

          <Card title="本次会话" subtitle={session ? shortId(session.session, 18) : "尚未开始"}>
            <div className="stat-grid">
              <Stat
                label="状态"
                value={
                  live ? (
                    <Pill tone="accent" dot>
                      运行中
                    </Pill>
                  ) : result ? (
                    <Pill tone={statusTone(result.status)}>{statusLabel(result.status)}</Pill>
                  ) : (
                    <Pill tone="muted">空闲</Pill>
                  )
                }
              />
              <Stat label="耗时" value={fmtDuration(elapsed)} />
              <Stat label="已用" value={fmtCu(spent)} />
              <Stat label="事件" value={events.length} />
            </div>
            <div className="meta-foot">
              {session ? (
                <>
                  <KV k="模型" v={session.model} mono />
                  <KV k="信任" v={session.trust} />
                  <KV k="预算" v={fmtCu(session.budget)} />
                </>
              ) : (
                <span className="muted tiny">等待第一行 session 事件。</span>
              )}
            </div>
            {session && (
              <Button
                size="sm"
                variant="ghost"
                icon={<IconArrowRight size={14} />}
                onClick={() => onOpenSession(session.session)}
              >
                在会话页查看
              </Button>
            )}
          </Card>

          {plan && (
            <Card
              title="计划"
              subtitle={`${plan.plan.steps.length} 步 · 预估 ${fmtCu(plan.plan.estimated_cu)}`}
            >
              <ol className="step-list">
                {steps.map((s) => (
                  <li className={`step step-${statusTone(s.status)}`} key={s.id}>
                    <span className="step-mark">
                      {s.status === "completed"
                        ? "✓"
                        : s.status === "running"
                          ? "▶"
                          : s.status === "pending"
                            ? "·"
                            : s.status === "verify_failed" || s.status === "failed"
                              ? "✗"
                              : "!"}
                    </span>
                    <div className="step-body">
                      <p className="step-goal">{s.goal}</p>
                      <div className="step-meta">
                        <code>{s.id}</code>
                        <Pill tone={statusTone(s.status)}>{statusLabel(s.status)}</Pill>
                        {s.writes && <span className="tiny muted">写盘</span>}
                        {s.seconds !== null && (
                          <span className="tiny muted">{fmtDuration(s.seconds * 1000)}</span>
                        )}
                      </div>
                      {s.verify.length > 0 && (
                        <p className="step-verify mono">$ {s.verify.join("  ·  ")}</p>
                      )}
                    </div>
                  </li>
                ))}
              </ol>
            </Card>
          )}
        </div>

        <div className="run-right">
          <Card
            title="事件流"
            subtitle={`${events.length} 条事件 · ${notes.length} 条提示`}
            flush
            actions={
              <div className="segmented segmented-sm">
                {(
                  [
                    ["all", "全部"],
                    ["step", "步骤"],
                    ["tool", "工具"],
                    ["verify", "验证"],
                  ] as const
                ).map(([value, label]) => (
                  <button
                    key={value}
                    className={`seg${filter === value ? " seg-on" : ""}`}
                    onClick={() => setFilter(value)}
                  >
                    {label}
                  </button>
                ))}
              </div>
            }
          >
            <div
              className="stream"
              ref={streamRef}
              onScroll={(e) => {
                const el = e.currentTarget;
                stickRef.current =
                  el.scrollHeight - el.scrollTop - el.clientHeight < 48;
              }}
            >
              {filtered.length === 0 && raw.length === 0 && (
                <div className="stream-empty">
                  {live ? (
                    <span className="muted tiny">等待事件落盘…</span>
                  ) : (
                    <span className="muted tiny">
                      开始执行后，这里按 seq 顺序出现事件。
                    </span>
                  )}
                </div>
              )}
              {filtered.map((ev) => {
                const meta = eventMeta(ev.kind);
                const open = openSeq === ev.seq;
                return (
                  <div
                    key={`${ev.seq}-${ev.kind}`}
                    className={`line line-${kindTone(ev.kind)}`}
                    onClick={() => setOpenSeq(open ? null : ev.seq)}
                  >
                    <span className="line-seq">{ev.seq}</span>
                    <span className="line-glyph">{meta.glyph}</span>
                    <div className="line-main">
                      <div className="line-head">
                        <span className="line-kind">{meta.label}</span>
                        <span className="line-time">{fmtClock(ev.at)}</span>
                      </div>
                      <p className="line-summary">
                        {truncate(eventSummary(ev.kind, ev.payload), 220) || "—"}
                      </p>
                      {open && (
                        <pre className="line-json">
                          {JSON.stringify(ev.payload, null, 2)}
                        </pre>
                      )}
                    </div>
                  </div>
                );
              })}
              {raw.map((r) => (
                <div className="line line-bad" key={`raw-${r.id}`}>
                  <span className="line-seq">!</span>
                  <span className="line-glyph">⚠</span>
                  <div className="line-main">
                    <div className="line-head">
                      <span className="line-kind">非 JSONL 输出</span>
                    </div>
                    <p className="line-summary mono">{truncate(r.text, 220)}</p>
                  </div>
                </div>
              ))}
            </div>
            {notes.length > 0 && (
              <details className="stderr">
                <summary>
                  stderr 提示（{notes.length}）
                  <span className="muted tiny"> · 不参与解析</span>
                </summary>
                <div className="stderr-body">
                  {notes.map((n) => (
                    <p className="mono" key={n.id}>
                      {n.text}
                    </p>
                  ))}
                </div>
              </details>
            )}
          </Card>

          {result && (
            <>
              <Card
                title="结果"
                subtitle={`退出码 ${result.exit_code}`}
                actions={
                  result.session ? (
                    <Button
                      size="sm"
                      icon={<IconArrowRight size={14} />}
                      onClick={() => onOpenSession(result.session)}
                    >
                      查看会话
                    </Button>
                  ) : undefined
                }
              >
                {result.error && <Notice tone="bad">{result.error}</Notice>}
                <div className="stat-grid">
                  <Stat
                    label="状态"
                    value={
                      <Pill tone={statusTone(result.status)}>{statusLabel(result.status)}</Pill>
                    }
                  />
                  <Stat label="耗时" value={fmtDuration(result.elapsed_ms)} />
                  <Stat label="花费" value={fmtCu(result.spent_cu)} />
                  <Stat
                    label="步骤"
                    value={
                      result.summary
                        ? `${result.summary.completed}/${result.summary.total}`
                        : "—"
                    }
                    hint={
                      result.summary && result.summary.failed > 0
                        ? `${result.summary.failed} 步未成功`
                        : undefined
                    }
                    tone={result.summary && result.summary.failed > 0 ? "warn" : "ok"}
                  />
                </div>

                {result.report_path && (
                  <div className="report-path">
                    <span className="label">报告</span>
                    <code className="ellipsis" title={result.report_path}>
                      {result.report_path}
                    </code>
                  </div>
                )}

                {costKinds.length > 0 && result.spent_cu ? (
                  <div className="cost-bars">
                    {costKinds.map(([kind, cu]) => (
                      <div className="cost-row" key={kind}>
                        <span className="cost-kind">{kind}</span>
                        <div className="cost-bar">
                          <span
                            className="cost-fill"
                            style={{ width: `${(cu / (result.spent_cu || 1)) * 100}%` }}
                          />
                        </div>
                        <span className="cost-val mono">{fmtCu(cu)}</span>
                      </div>
                    ))}
                  </div>
                ) : null}

                {result.outcomes && result.outcomes.length > 0 && (
                  <table className="table">
                    <thead>
                      <tr>
                        <th>步骤</th>
                        <th>状态</th>
                        <th className="num">轮次</th>
                        <th className="num">CU</th>
                        <th className="num">耗时</th>
                        <th>改动</th>
                      </tr>
                    </thead>
                    <tbody>
                      {result.outcomes.map((o) => (
                        <tr key={o.step_id}>
                          <td>
                            <div className="cell-title">{o.goal}</div>
                            <code className="tiny muted">{o.step_id}</code>
                            {o.message && (
                              <div className="tiny text-warn cell-msg">{truncate(o.message, 160)}</div>
                            )}
                          </td>
                          <td>
                            <Pill tone={statusTone(o.status)}>{statusLabel(o.status)}</Pill>
                          </td>
                          <td className="num">{o.rounds}</td>
                          <td className="num">{o.cu.toFixed(2)}</td>
                          <td className="num">{fmtDuration(o.duration_ms)}</td>
                          <td className="tiny">
                            {o.changed.length ? o.changed.join(", ") : "—"}
                          </td>
                        </tr>
                      ))}
                    </tbody>
                  </table>
                )}

                {result.status === "planned" && (
                  <Notice tone="info" title="试运行完成">
                    计划已生成，没有执行任何写步骤。
                  </Notice>
                )}
              </Card>
            </>
          )}

          {!live && !result && phase === "done" && (
            <Card>
              <Empty
                icon={<IconAlert size={22} />}
                title="进程结束了，但没有 result 行"
                hint={`退出码 ${exitCode ?? "未知"}：说明在生成会话或计划时失败，原因见 stderr 提示。`}
                action={
                  <Button
                    size="sm"
                    icon={<IconRefresh size={14} />}
                    onClick={begin}
                  >
                    重试
                  </Button>
                }
              />
            </Card>
          )}

          {phase === "idle" && !result && (
            <Card>
              <Empty
                icon={<IconX size={22} />}
                title="还没有执行记录"
                hint="左侧填任务并开始；每一步都会先建检查点，验证通过才算完成。"
              />
            </Card>
          )}
        </div>
      </div>
    </div>
  );
}
