import { useCallback, useEffect, useMemo, useState } from "react";

import type { SessionRow } from "../types";
import { commandError, parseJson, runLoom } from "../lib/loom";
import {
  eventMeta,
  eventSummary,
  fmtClock,
  fmtCu,
  fmtDateTime,
  kindTone,
  shortId,
  statusLabel,
  statusTone,
  timeAgo,
  truncate,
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
} from "../components/ui";
import {
  IconArrowRight,
  IconEdit,
  IconLayers,
  IconRefresh,
  IconSearch,
  IconTrash,
} from "../components/icons";

export default function Sessions({
  settings,
  selectedId,
  onSelect,
  onResume,
}: {
  settings: Settings;
  selectedId: string | null;
  onSelect: (id: string | null) => void;
  onResume: (id: string) => void;
}) {
  const [rows, setRows] = useState<SessionRow[]>([]);
  const [loading, setLoading] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [filter, setFilter] = useState("");
  const [allRepos, setAllRepos] = useState(false);
  const [tick, setTick] = useState(0);

  const [detail, setDetail] = useState<SessionRow | null>(null);
  const [detailLoading, setDetailLoading] = useState(false);
  const [detailError, setDetailError] = useState<string | null>(null);
  const [showRaw, setShowRaw] = useState(false);
  const [renaming, setRenaming] = useState(false);
  const [renameValue, setRenameValue] = useState("");
  const [confirmDelete, setConfirmDelete] = useState(false);
  const [busy, setBusy] = useState(false);

  const repo = settings.repo.trim();

  const loadRows = useCallback(async () => {
    if (!repo) return;
    setLoading(true);
    setError(null);
    try {
      const args = ["sessions", "list"];
      if (allRepos) args.push("--all");
      const result = await runLoom(settings, args, { json: true, timeoutMs: 30_000 });
      if (!result.stdout.trim()) throw commandError(result, "读取会话");
      setRows(parseJson<SessionRow[]>(result.stdout));
    } catch (e) {
      setError(e instanceof Error ? e.message : String(e));
    } finally {
      setLoading(false);
    }
  }, [repo, settings, allRepos]);

  useEffect(() => {
    void loadRows();
  }, [loadRows, tick]);

  const loadDetail = useCallback(
    async (id: string) => {
      setDetailLoading(true);
      setDetailError(null);
      try {
        const result = await runLoom(
          settings,
          ["sessions", "show", id, "--events", "40"],
          { json: true, timeoutMs: 30_000 },
        );
        if (!result.stdout.trim()) throw commandError(result, "读取会话详情");
        const row = parseJson<SessionRow>(result.stdout);
        setDetail(row);
        setRenameValue(row.name ?? "");
      } catch (e) {
        setDetailError(e instanceof Error ? e.message : String(e));
      } finally {
        setDetailLoading(false);
      }
    },
    [settings],
  );

  useEffect(() => {
    setConfirmDelete(false);
    setRenaming(false);
    if (!selectedId) {
      setDetail(null);
      return;
    }
    void loadDetail(selectedId);
  }, [selectedId, loadDetail, tick]);

  useEffect(() => {
    if (!selectedId && rows.length > 0 && !loading) {
      onSelect(rows[0].id);
    }
  }, [rows, selectedId, loading, onSelect]);

  const visible = useMemo(() => {
    const q = filter.trim().toLowerCase();
    if (!q) return rows;
    return rows.filter((r) =>
      [r.id, r.name ?? "", r.model, r.status, r.repo_path]
        .join(" ")
        .toLowerCase()
        .includes(q),
    );
  }, [rows, filter]);

  const act = async (fn: () => Promise<void>) => {
    setBusy(true);
    setDetailError(null);
    try {
      await fn();
    } catch (e) {
      setDetailError(e instanceof Error ? e.message : String(e));
    } finally {
      setBusy(false);
    }
  };

  const doRename = () =>
    act(async () => {
      if (!detail || !renameValue.trim()) return;
      const result = await runLoom(
        settings,
        ["sessions", "rename", detail.id, renameValue.trim()],
        { timeoutMs: 20_000 },
      );
      if (result.code !== 0) throw commandError(result, "重命名");
      setRenaming(false);
      setTick((t) => t + 1);
    });

  const doDelete = () =>
    act(async () => {
      if (!detail) return;
      const result = await runLoom(
        settings,
        ["sessions", "delete", detail.id],
        { timeoutMs: 30_000 },
      );
      if (result.code !== 0) throw commandError(result, "删除会话");
      setConfirmDelete(false);
      setDetail(null);
      onSelect(null);
      setTick((t) => t + 1);
    });

  if (!repo) {
    return (
      <div className="page">
        <Card>
          <Empty
            icon={<IconLayers size={26} />}
            title="先选择仓库"
            hint="会话按仓库归档。到「设置」里指定仓库后，这里会列出对应的执行记录。"
          />
        </Card>
      </div>
    );
  }

  const usage = detail?.usage_cu ?? 0;
  const budget = detail?.budget ?? 0;

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <p className="eyebrow">会话</p>
          <h1>执行轨迹</h1>
          <p className="page-sub">
            事件追加写、只读回放。任何状态变化都是一条新事件。
          </p>
        </div>
        <div className="head-actions">
          <label className="check">
            <input
              type="checkbox"
              checked={allRepos}
              onChange={(e) => setAllRepos(e.target.checked)}
            />
            <span>包含其它仓库</span>
          </label>
          <Button icon={<IconRefresh size={15} />} onClick={() => setTick((t) => t + 1)} loading={loading}>
            刷新
          </Button>
        </div>
      </header>

      {error && (
        <Notice tone="bad" title="读取失败">
          {error}
        </Notice>
      )}

      <div className="sessions-grid">
        <Card
          title={`会话（${rows.length}）`}
          flush
          className="list-card"
          actions={
            <div className="search">
              <IconSearch size={14} />
              <input
                className="search-input"
                placeholder="过滤 id / 名称 / 模型"
                value={filter}
                onChange={(e) => setFilter(e.target.value)}
              />
            </div>
          }
        >
          {loading && rows.length === 0 ? (
            <Spinner label="读取会话…" />
          ) : visible.length === 0 ? (
            <Empty
              icon={<IconLayers size={22} />}
              title={rows.length === 0 ? "还没有会话" : "没有匹配项"}
              hint={
                rows.length === 0
                  ? "执行一次任务后，这里会出现可回放的轨迹。"
                  : "换个关键词试试。"
              }
            />
          ) : (
            <ul className="session-list">
              {visible.map((row) => {
                const active = row.id === selectedId;
                const cu = row.usage_cu ?? 0;
                return (
                  <li key={row.id}>
                    <button
                      className={`session-item${active ? " is-active" : ""}`}
                      onClick={() => onSelect(row.id)}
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
                        <span>{cu.toFixed(2)} CU</span>
                        <span className="ellipsis">{row.model}</span>
                      </div>
                    </button>
                  </li>
                );
              })}
            </ul>
          )}
        </Card>

        <div className="detail-col">
          {detailLoading && !detail && <Spinner label="读取详情…" />}

          {detailError && (
            <Notice tone="bad" title="操作失败">
              {detailError}
            </Notice>
          )}

          {!selectedId && !detailLoading && (
            <Card>
              <Empty
                icon={<IconArrowRight size={22} />}
                title="选择一条会话"
                hint="左侧列表里点一条，查看它的计划、事件与成本。"
              />
            </Card>
          )}

          {detail && (
            <>
              <Card
                title={detail.name?.trim() || "未命名会话"}
                subtitle={<span className="mono">{detail.id}</span>}
                actions={
                  <div className="head-actions">
                    <Button
                      size="sm"
                      icon={<IconArrowRight size={14} />}
                      onClick={() => onResume(detail.id)}
                      disabled={detail.status === "done" || detail.status === "completed"}
                      title={
                        detail.status === "done" || detail.status === "completed"
                          ? "会话已完成"
                          : undefined
                      }
                    >
                      续跑
                    </Button>
                    <Button
                      size="sm"
                      variant="ghost"
                      icon={<IconEdit size={14} />}
                      onClick={() => setRenaming((v) => !v)}
                    >
                      重命名
                    </Button>
                    {confirmDelete ? (
                      <Button
                        size="sm"
                        variant="danger"
                        icon={<IconTrash size={14} />}
                        onClick={doDelete}
                        loading={busy}
                      >
                        确认删除
                      </Button>
                    ) : (
                      <Button
                        size="sm"
                        variant="ghost"
                        icon={<IconTrash size={14} />}
                        onClick={() => setConfirmDelete(true)}
                      >
                        删除
                      </Button>
                    )}
                  </div>
                }
              >
                {renaming && (
                  <div className="inline-form">
                    <input
                      className="input"
                      value={renameValue}
                      placeholder="会话名称"
                      onChange={(e) => setRenameValue(e.target.value)}
                      onKeyDown={(e) => {
                        if (e.key === "Enter") void doRename();
                        if (e.key === "Escape") setRenaming(false);
                      }}
                      autoFocus
                    />
                    <Button size="sm" variant="primary" onClick={doRename} loading={busy}>
                      保存
                    </Button>
                    <Button size="sm" variant="ghost" onClick={() => setRenaming(false)}>
                      取消
                    </Button>
                  </div>
                )}

                <div className="stat-grid">
                  <div className="stat">
                    <span className="stat-label">状态</span>
                    <span className="stat-value">
                      <Pill tone={statusTone(detail.status)}>{statusLabel(detail.status)}</Pill>
                    </span>
                  </div>
                  <div className="stat">
                    <span className="stat-label">预算</span>
                    <span className="stat-value">{fmtCu(budget)}</span>
                    <span className="stat-hint">已用 {fmtCu(usage)}</span>
                  </div>
                  <div className="stat">
                    <span className="stat-label">事件</span>
                    <span className="stat-value">{detail.event_total ?? 0}</span>
                    <span className="stat-hint">最近 {detail.events?.length ?? 0} 条</span>
                  </div>
                  <div className="stat">
                    <span className="stat-label">开始</span>
                    <span className="stat-value small">{fmtDateTime(detail.started_at)}</span>
                    <span className="stat-hint">
                      {detail.ended_at ? `结束 ${fmtDateTime(detail.ended_at)}` : "未结束"}
                    </span>
                  </div>
                </div>

                <div className="budget-row">
                  <Progress
                    value={budget > 0 ? usage / budget : 0}
                    tone={budget > 0 && usage / budget > 0.8 ? "warn" : "accent"}
                  />
                  <span className="muted tiny">
                    {budget > 0 ? `${((usage / budget) * 100).toFixed(0)}% 预算` : "无预算上限"}
                  </span>
                </div>

                <div className="kv-grid">
                  <KV k="仓库" v={<span className="ellipsis">{detail.repo_path}</span>} mono />
                  <KV k="模型" v={detail.model} mono />
                  <KV k="信任" v={detail.trust_level} />
                  <KV k="父会话" v={detail.parent_id ?? "—"} mono />
                </div>
              </Card>

              <Card
                title="事件"
                subtitle={`最近 ${detail.events?.length ?? 0} 条`}
                actions={
                  <Button size="sm" variant="ghost" onClick={() => setShowRaw((v) => !v)}>
                    {showRaw ? "看时间线" : "看原始 JSON"}
                  </Button>
                }
              >
                {showRaw ? (
                  <pre className="json-block">
                    {JSON.stringify(detail.events ?? [], null, 2)}
                  </pre>
                ) : (detail.events?.length ?? 0) === 0 ? (
                  <p className="muted tiny">这个会话没有事件。</p>
                ) : (
                  <ol className="event-list">
                    {detail.events?.map((ev) => {
                      const meta = eventMeta(ev.kind);
                      return (
                        <li className={`event-row event-${kindTone(ev.kind)}`} key={ev.seq}>
                          <span className="event-seq">{ev.seq}</span>
                          <span className="event-glyph">{meta.glyph}</span>
                          <div className="event-main">
                            <div className="event-head">
                              <span>{meta.label}</span>
                              <span className="muted tiny">{fmtClock(ev.at)}</span>
                            </div>
                            <p className="event-summary">
                              {truncate(eventSummary(ev.kind, ev.payload), 180) || "—"}
                            </p>
                          </div>
                        </li>
                      );
                    })}
                  </ol>
                )}
              </Card>
            </>
          )}
        </div>
      </div>
    </div>
  );
}
