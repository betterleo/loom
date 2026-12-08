import { useCallback, useEffect, useMemo, useState } from "react";

import type { CostAll, CostSession, SessionRow } from "../types";
import { commandError, parseJson, runLoom } from "../lib/loom";
import {
  fmtCu,
  kindEntries,
  shortId,
  statusLabel,
  statusTone,
  timeAgo,
} from "../lib/format";
import type { Settings } from "../lib/settings";
import {
  Button,
  Card,
  Empty,
  KV,
  Notice,
  Pill,
  Progress,
  Spinner,
  Stat,
} from "../components/ui";
import { IconCoins, IconRefresh } from "../components/icons";

const TONES = ["accent", "info", "ok", "warn", "bad", "muted"] as const;

function KindsChart({ byKind, total }: { byKind: unknown; total: number }) {
  const entries = useMemo(() => kindEntries(byKind).sort((a, b) => b[1] - a[1]), [byKind]);
  if (entries.length === 0) {
    return <p className="muted tiny">还没有成本记录。</p>;
  }
  return (
    <div className="kind-list">
      {entries.map(([kind, cu], i) => {
        const share = total > 0 ? cu / total : 0;
        return (
          <div className="kind-row" key={kind}>
            <span className="kind-label">{kind}</span>
            <Progress value={share} tone={TONES[i % TONES.length]} />
            <span className="kind-cu mono">{fmtCu(cu)}</span>
            <span className="kind-pct mono">{(share * 100).toFixed(0)}%</span>
          </div>
        );
      })}
    </div>
  );
}

export default function Cost({
  settings,
  onOpenSession,
}: {
  settings: Settings;
  onOpenSession: (id: string) => void;
}) {
  const [rows, setRows] = useState<SessionRow[]>([]);
  const [all, setAll] = useState<CostAll | null>(null);
  const [selected, setSelected] = useState<string | null>(null);
  const [detail, setDetail] = useState<CostSession | null>(null);
  const [loading, setLoading] = useState(false);
  const [detailLoading, setDetailLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [tick, setTick] = useState(0);

  const repo = settings.repo.trim();

  const load = useCallback(async () => {
    if (!repo) return;
    setLoading(true);
    setError(null);
    try {
      const [sessions, summary] = await Promise.all([
        runLoom(settings, ["sessions", "list"], { json: true, timeoutMs: 30_000 }),
        runLoom(settings, ["cost", "--all"], { json: true, timeoutMs: 30_000 }),
      ]);
      if (!sessions.stdout.trim()) throw commandError(sessions, "读取会话");
      setRows(parseJson<SessionRow[]>(sessions.stdout));
      if (summary.stdout.trim()) {
        setAll(parseJson<CostAll>(summary.stdout));
      } else {
        setAll({ sessions: 0, total_cu: 0, by_kind: {} });
      }
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, [repo, settings]);

  useEffect(() => {
    void load();
  }, [load, tick]);

  const loadDetail = useCallback(
    async (id: string) => {
      setDetailLoading(true);
      try {
        const result = await runLoom(settings, ["cost", "--session", id], {
          json: true,
          timeoutMs: 30_000,
        });
        if (!result.stdout.trim()) throw commandError(result, "读取成本");
        setDetail(parseJson<CostSession>(result.stdout));
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      } finally {
        setDetailLoading(false);
      }
    },
    [settings],
  );

  useEffect(() => {
    if (!selected && rows.length > 0) setSelected(rows[0].id);
  }, [rows, selected]);

  useEffect(() => {
    if (selected) void loadDetail(selected);
  }, [selected, loadDetail, tick]);

  const selectedRow = rows.find((r) => r.id === selected) ?? null;
  const ratio =
    detail && detail.budget > 0 ? detail.total_cu / detail.budget : 0;
  const topKind = detail
    ? kindEntries(detail.by_kind).sort((a, b) => b[1] - a[1])[0]
    : null;

  if (!repo) {
    return (
      <div className="page">
        <Card>
          <Empty
            icon={<IconCoins size={26} />}
            title="先选择仓库"
            hint="成本按会话记账。指定仓库后才能汇总这里的执行花费。"
          />
        </Card>
      </div>
    );
  }

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <p className="eyebrow">成本</p>
          <h1>成本账本</h1>
          <p className="page-sub">
            每次模型调用与验证都记入事件；预算在执行前拦截，而不是事后提醒。
          </p>
        </div>
        <div className="head-actions">
          <Button
            icon={<IconRefresh size={15} />}
            onClick={() => setTick((t) => t + 1)}
            loading={loading}
          >
            刷新
          </Button>
        </div>
      </header>

      {error && (
        <Notice tone="bad" title="读取失败">
          {error}
        </Notice>
      )}

      {loading && !all && <Spinner label="汇总成本…" />}

      {all && rows.length === 0 && (
        <Card>
          <Empty
            icon={<IconCoins size={26} />}
            title="这个仓库还没有会话"
            hint="执行一次任务后，成本会按会话、按类别出现在这里。"
          />
        </Card>
      )}

      {all && rows.length > 0 && (
        <>
          <div className="grid grid-3">
            <Card title="合计" subtitle={`${all.sessions} 个会话`}>
              <div className="big-number">{fmtCu(all.total_cu)}</div>
              <p className="muted tiny">这个仓库累计的模型与验证成本。</p>
            </Card>
            <Card title="类别" className="span-2">
              <KindsChart byKind={all.by_kind} total={all.total_cu} />
            </Card>
          </div>

          <div className="cost-grid">
            <Card title="会话" subtitle="按开始时间排序" flush className="list-card">
              <ul className="session-list">
                {rows.map((row) => (
                  <li key={row.id}>
                    <button
                      className={`session-item${row.id === selected ? " is-active" : ""}`}
                      onClick={() => setSelected(row.id)}
                    >
                      <div className="session-top">
                        <Pill tone={statusTone(row.status)} dot>
                          {statusLabel(row.status)}
                        </Pill>
                        <span className="session-when">{timeAgo(row.started_at)}</span>
                      </div>
                      <p className="session-name">
                        {row.name?.trim() || "未命名会话"}
                      </p>
                      <div className="session-meta">
                        <code>{shortId(row.id, 14)}</code>
                        <span>{fmtCu(row.usage_cu ?? 0)}</span>
                        <span className="ellipsis">{row.model}</span>
                      </div>
                    </button>
                  </li>
                ))}
              </ul>
            </Card>

            <div className="detail-col">
              {detailLoading && !detail && <Spinner label="读取会话成本…" />}

              {detail && (
                <>
                  <Card
                    title="会话成本"
                    subtitle={<span className="mono">{detail.session}</span>}
                    actions={
                      selectedRow ? (
                        <Button size="sm" onClick={() => onOpenSession(selectedRow.id)}>
                          查看会话
                        </Button>
                      ) : undefined
                    }
                  >
                    <div className="stat-grid">
                      <Stat label="已用" value={fmtCu(detail.total_cu)} />
                      <Stat label="预算" value={fmtCu(detail.budget)} />
                      <Stat label="剩余" value={fmtCu(detail.remaining)} />
                      <Stat
                        label="占比"
                        value={`${(ratio * 100).toFixed(0)}%`}
                        tone={ratio > 0.8 ? "warn" : ratio > 0.5 ? "info" : "ok"}
                      />
                    </div>
                    <div className="budget-row">
                      <Progress value={ratio} tone={ratio > 0.8 ? "warn" : "accent"} />
                      <span className="muted tiny">
                        {ratio > 0.8
                          ? "接近上限，下一次执行可能被预算闸门拦住"
                          : "预算充足"}
                      </span>
                    </div>

                    <div className="kv-grid">
                      <KV
                        k="最大类别"
                        v={topKind ? `${topKind[0]} · ${fmtCu(topKind[1])}` : "—"}
                      />
                      <KV
                        k="会话状态"
                        v={selectedRow ? statusLabel(selectedRow.status) : "—"}
                      />
                      <KV k="模型" v={selectedRow?.model ?? "—"} mono />
                      <KV
                        k="开始"
                        v={selectedRow ? timeAgo(selectedRow.started_at) : "—"}
                      />
                    </div>
                  </Card>

                  <Card title="分解" subtitle="按成本类别">
                    <KindsChart byKind={detail.by_kind} total={detail.total_cu} />
                  </Card>
                </>
              )}
            </div>
          </div>
        </>
      )}
    </div>
  );
}
