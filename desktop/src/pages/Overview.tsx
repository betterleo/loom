import { useCallback, useEffect, useState } from "react";

import type { DoctorReport } from "../types";
import {
  commandError,
  detectLoom,
  parseJson,
  runLoom,
  inTauri,
} from "../lib/loom";
import { fmtBytes, fmtDuration } from "../lib/format";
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
import {
  IconArrowRight,
  IconFolder,
  IconRefresh,
  IconSpark,
} from "../components/icons";

const DIR_LABELS: Record<string, string> = {
  config: "配置",
  index: "索引",
  sessions: "会话",
  txn: "事务",
  accept: "验收",
};

export default function Overview({
  settings,
  onOpenSettings,
  onOpenCost,
}: {
  settings: Settings;
  onOpenSettings: () => void;
  onOpenCost: () => void;
}) {
  const [report, setReport] = useState<DoctorReport | null>(null);
  const [loading, setLoading] = useState(false);
  const [fixing, setFixing] = useState(false);
  const [error, setError] = useState<string | null>(null);
  const [checkedAt, setCheckedAt] = useState<number | null>(null);
  const [bin, setBin] = useState<string>("");
  const [elapsed, setElapsed] = useState<number | null>(null);

  const repo = settings.repo.trim();

  const load = useCallback(
    async (opts: { fix?: boolean } = {}) => {
      if (!repo) return;
      const started = performance.now();
      setError(null);
      if (opts.fix) setFixing(true);
      else setLoading(true);
      try {
        const args = ["doctor"];
        if (opts.fix) args.push("--fix");
        const result = await runLoom(settings, args, {
          json: true,
          timeoutMs: 90_000,
        });
        if (!result.stdout.trim()) {
          throw commandError(result, "环境诊断");
        }
        const data = parseJson<DoctorReport>(result.stdout);
        setReport(data);
        setCheckedAt(Date.now());
        setElapsed(performance.now() - started);
      } catch (e) {
        setError(e instanceof Error ? e.message : String(e));
      } finally {
        setLoading(false);
        setFixing(false);
      }
    },
    [repo, settings],
  );

  useEffect(() => {
    if (!repo) {
      setReport(null);
      return;
    }
    void load();
    detectLoom(settings)
      .then(setBin)
      .catch(() => setBin(""));
    // Re-run only when the inputs that change diagnosis change.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [repo, settings.bin, settings.model, settings.backend, settings.backendUrl, settings.trust]);

  if (!repo) {
    return (
      <div className="page">
        <header className="page-head">
          <div>
            <p className="eyebrow">概览</p>
            <h1>先选定一个仓库</h1>
          </div>
        </header>
        <Card>
          <Empty
            icon={<IconFolder size={26} />}
            title="还没有指定仓库"
            hint="Loom 只在你选择的仓库里读代码、建检查点、执行验证。桌面端不会猜测路径。"
            action={
              <Button variant="primary" icon={<IconFolder size={15} />} onClick={onOpenSettings}>
                选择仓库
              </Button>
            }
          />
        </Card>
      </div>
    );
  }

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <p className="eyebrow">概览</p>
          <h1>环境体检</h1>
          <p className="page-sub mono">{report?.repo ?? repo}</p>
        </div>
        <div className="head-actions">
          <Button
            icon={<IconRefresh size={15} />}
            onClick={() => void load()}
            loading={loading}
          >
            重新检查
          </Button>
          {report && !report.ok && (
            <Button
              variant="primary"
              icon={<IconSpark size={15} />}
              onClick={() => void load({ fix: true })}
              loading={fixing}
            >
              自动修复
            </Button>
          )}
        </div>
      </header>

      {!inTauri && (
        <Notice tone="warn" title="浏览器预览模式">
          当前不在 Tauri 容器里，所有命令调用都会失败。请用{" "}
          <code>npm run tauri dev</code> 启动。
        </Notice>
      )}

      {error && (
        <Notice tone="bad" title="诊断失败">
          {error}
        </Notice>
      )}

      {loading && !report && <Spinner label="正在运行 loom doctor …" />}

      {report && (
        <>
          <div className={`hero-banner ${report.ok ? "hero-ok" : "hero-bad"}`}>
            <div className="hero-mark">
              {report.ok ? <span className="hero-check">✓</span> : <span className="hero-x">!</span>}
            </div>
            <div className="hero-copy">
              <h2>
                {report.ok
                  ? `${report.checks} 项检查全部通过`
                  : `${report.problems.length} 个问题待处理`}
              </h2>
              <p>
                {report.ok
                  ? "后端、索引、目录与上下文比例都可用，可以开始执行任务。"
                  : report.problems[0] ?? "查看下方明细。"}
              </p>
            </div>
            {report.ok && (
              <Button variant="primary" icon={<IconArrowRight size={15} />} onClick={onOpenCost}>
                看成本
              </Button>
            )}
          </div>

          <div className="grid grid-4">
            <Card title="后端" subtitle={report.backend.kind}>
              <div className="stack-sm">
                <div className="row-between">
                  <span className="label">连通性</span>
                  {report.backend.offline ? (
                    <Pill tone="muted">离线检查</Pill>
                  ) : report.backend.reachable ? (
                    <Pill tone="ok" dot>
                      可达
                    </Pill>
                  ) : (
                    <Pill tone="bad" dot>
                      不可达
                    </Pill>
                  )}
                </div>
                <KV k="模型" v={report.backend.model} mono />
                <KV k="并发" v={report.backend.concurrency} />
                <KV k="地址" v={<span className="ellipsis">{report.backend.url}</span>} mono />
                {report.backend.reachable && report.backend.model_found === false && (
                  <Pill tone="warn">模型未在清单中（共 {report.backend.model_count} 个）</Pill>
                )}
                {report.backend.error && (
                  <p className="tiny text-bad ellipsis" title={report.backend.error}>
                    {report.backend.error}
                  </p>
                )}
              </div>
            </Card>

            <Card title="索引" subtitle={report.index ? "已建立" : "未建立"}>
              {report.index ? (
                <div className="stat-grid">
                  <Stat label="文件" value={report.index.files} />
                  <Stat label="符号" value={report.index.symbols} />
                  <Stat label="引用" value={report.index.refs} />
                  <Stat label="体积" value={fmtBytes(report.index.bytes)} />
                </div>
              ) : (
                <p className="muted tiny">
                  索引为空。运行 <code>loom index</code> 后检索类功能才会生效。
                </p>
              )}
            </Card>

            <Card title="上下文" subtitle="装配比例">
              <div className="stack-sm">
                <div className="ratio-row">
                  <span className="ratio-value">{(report.context_ratio * 100).toFixed(0)}%</span>
                  <Pill tone={report.context_ratio_valid ? "ok" : "bad"}>
                    {report.context_ratio_valid ? "合计正确" : "应为 100%"}
                  </Pill>
                </div>
                <Progress
                  value={report.context_ratio}
                  tone={report.context_ratio_valid ? "ok" : "bad"}
                />
                <p className="muted tiny">检索 / 代码 / 历史 / 记忆的预算切分。</p>
              </div>
            </Card>

            <Card title="事务" subtitle="写步骤的撤销锚点">
              <div className="stat-grid">
                <Stat
                  label="未完成"
                  value={report.pending_transactions}
                  tone={report.pending_transactions > 0 ? "warn" : "ok"}
                />
                <Stat label="本次回滚" value={report.transactions_rolled_back} />
                <Stat label="git" value={report.git ? "就绪" : "缺失"} tone={report.git ? "ok" : "bad"} />
                <Stat label="检查耗时" value={fmtDuration(elapsed)} />
              </div>
            </Card>
          </div>

          <div className="grid grid-2">
            <Card title="目录" subtitle="配置、索引、会话、事务与验收产物">
              <div className="dir-list">
                {Object.entries(report.dirs).map(([key, dir]) => (
                  <div className="dir-row" key={key}>
                    <span className={`dir-mark ${dir.ok ? "ok" : "bad"}`}>
                      {dir.ok ? "✓" : "✗"}
                    </span>
                    <span className="dir-label">{DIR_LABELS[key] ?? key}</span>
                    <span className="dir-path mono ellipsis" title={dir.path}>
                      {dir.path}
                    </span>
                  </div>
                ))}
              </div>
            </Card>

            <Card title="问题" subtitle={report.ok ? "无" : `${report.problems.length} 条`}>
              {report.problems.length === 0 ? (
                <p className="muted tiny">没有发现问题。</p>
              ) : (
                <ul className="problem-list">
                  {report.problems.map((p, i) => (
                    <li key={i}>{p}</li>
                  ))}
                </ul>
              )}
              <div className="meta-foot">
                <span className="muted tiny">
                  二进制 <span className="mono">{bin || "loom"}</span>
                </span>
                {checkedAt && (
                  <span className="muted tiny">
                    检查于 {new Date(checkedAt).toLocaleTimeString("zh-CN", { hour12: false })}
                  </span>
                )}
              </div>
            </Card>
          </div>
        </>
      )}
    </div>
  );
}
