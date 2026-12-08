import { useCallback, useEffect, useMemo, useState } from "react";
import { open } from "@tauri-apps/plugin-dialog";

import {
  appVersion,
  commandError,
  detectLoom,
  globalArgs,
  inTauri,
  parseJson,
  runLoom,
} from "../lib/loom";
import type { DoctorReport } from "../types";
import { updateSettings, type Settings } from "../lib/settings";
import {
  Button,
  Card,
  KV,
  Notice,
  Pill,
} from "../components/ui";
import {
  IconCheck,
  IconFolder,
  IconRefresh,
  IconSliders,
  IconSpark,
} from "../components/icons";

const TRUST_LEVELS = [
  { id: "L0", name: "只读", hint: "只允许读取与检索，任何写盘/命令都拒绝。" },
  { id: "L1", name: "可写", hint: "允许写文件，命令执行需确认。" },
  { id: "L2", name: "受控", hint: "白名单命令自动执行，其余需确认（默认）。" },
  { id: "L3", name: "自主", hint: "执行与提交可自动，推送仍需确认。" },
  { id: "L4", name: "全权", hint: "全部允许，含推送；只在可丢弃的仓库里用。" },
];

const BACKENDS = [
  { id: "", name: "跟随配置" },
  { id: "ollama", name: "Ollama" },
  { id: "openai-compat", name: "OpenAI 兼容" },
];

export default function SettingsPage({
  settings,
  onOpenOverview,
}: {
  settings: Settings;
  onOpenOverview: () => void;
}) {
  const [draft, setDraft] = useState<Settings>(settings);
  const [savedAt, setSavedAt] = useState<number | null>(null);
  const [bin, setBin] = useState("");
  const [binError, setBinError] = useState<string | null>(null);
  const [testing, setTesting] = useState(false);
  const [testResult, setTestResult] = useState<DoctorReport | null>(null);
  const [testError, setTestError] = useState<string | null>(null);
  const [version, setVersion] = useState("");
  const [pickError, setPickError] = useState<string | null>(null);

  useEffect(() => {
    setDraft(settings);
  }, [settings]);

  useEffect(() => {
    appVersion().then(setVersion).catch(() => setVersion(""));
  }, []);

  const dirty = useMemo(
    () => JSON.stringify(draft) !== JSON.stringify(settings),
    [draft, settings],
  );

  const patch = (p: Partial<Settings>) => setDraft((d) => ({ ...d, ...p }));

  const pickRepo = async () => {
    setPickError(null);
    if (!inTauri) {
      setPickError("文件夹选择器只在桌面端可用。可以直接手动填写路径。");
      return;
    }
    try {
      const picked = await open({ directory: true, multiple: false, title: "选择仓库" });
      if (typeof picked === "string") patch({ repo: picked });
    } catch (e) {
      setPickError(e instanceof Error ? e.message : String(e));
    }
  };

  const checkBin = useCallback(async () => {
    setBinError(null);
    try {
      const path = await detectLoom(draft);
      setBin(path);
    } catch (e) {
      setBinError(e instanceof Error ? e.message : String(e));
    }
  }, [draft]);

  useEffect(() => {
    if (!draft.repo.trim()) {
      setBin("");
      return;
    }
    const timer = setTimeout(() => {
      detectLoom(draft)
        .then((path) => {
          setBin(path);
          setBinError(null);
        })
        .catch((e) => setBinError(e instanceof Error ? e.message : String(e)));
    }, 300);
    return () => clearTimeout(timer);
    // Only path resolution inputs matter here; other fields are irrelevant.
    // eslint-disable-next-line react-hooks/exhaustive-deps
  }, [draft.repo, draft.bin]);

  const save = () => {
    updateSettings(draft);
    setSavedAt(Date.now());
  };

  const test = async () => {
    setTesting(true);
    setTestError(null);
    setTestResult(null);
    try {
      const result = await runLoom(draft, ["doctor"], {
        json: true,
        timeoutMs: 90_000,
      });
      if (!result.stdout.trim()) throw commandError(result, "诊断");
      setTestResult(parseJson<DoctorReport>(result.stdout));
    } catch (e) {
      setTestError(e instanceof Error ? e.message : String(e));
    } finally {
      setTesting(false);
    }
  };

  const preview = globalArgs(draft, { json: true });
  const previewLine = `loom ${[...preview, "doctor"].join(" ")}`;

  return (
    <div className="page">
      <header className="page-head">
        <div>
          <p className="eyebrow">设置</p>
          <h1>连接与边界</h1>
          <p className="page-sub">
            桌面端不做策略决策：这些值原样传给 CLI，由 trust 与预算闸门执行。
          </p>
        </div>
        <div className="head-actions">
          {dirty && <Pill tone="warn">有未保存的修改</Pill>}
          <Button variant="primary" icon={<IconCheck size={15} />} onClick={save} disabled={!dirty}>
            保存设置
          </Button>
        </div>
      </header>

      {savedAt && !dirty && (
        <Notice tone="ok">
          已保存到本机（localStorage），新启动的窗口会沿用。
        </Notice>
      )}

      {!inTauri && (
        <Notice tone="warn" title="浏览器预览模式">
          当前不在 Tauri 容器里，保存可用，但命令与文件夹选择会失败。
        </Notice>
      )}

      <div className="grid grid-2">
        <Card title="仓库" subtitle="命令的工作目录，也是检查点与索引的范围">
          <div className="field">
            <label className="field-label">路径</label>
            <div className="input-row">
              <input
                className="input mono"
                placeholder="/Users/me/code/project"
                value={draft.repo}
                onChange={(e) => patch({ repo: e.target.value })}
              />
              <Button icon={<IconFolder size={15} />} onClick={pickRepo}>
                选择
              </Button>
            </div>
            {pickError && <p className="field-hint text-bad">{pickError}</p>}
            <p className="field-hint">
              必须是 git 仓库，否则写步骤会被拒绝；需要时可在执行页显式放宽。
            </p>
          </div>

          <div className="field">
            <label className="field-label">loom 二进制</label>
            <div className="input-row">
              <input
                className="input mono"
                placeholder="留空自动查找 target/release/loom → target/debug/loom → PATH"
                value={draft.bin}
                onChange={(e) => patch({ bin: e.target.value })}
              />
              <Button icon={<IconRefresh size={15} />} onClick={() => void checkBin()}>
                检测
              </Button>
            </div>
            {binError ? (
              <p className="field-hint text-bad">{binError}</p>
            ) : (
              <p className="field-hint">
                解析为 <code>{bin || "—"}</code>
              </p>
            )}
          </div>

          <div className="field">
            <label className="field-label">信任级别</label>
            <div className="trust-list">
              {TRUST_LEVELS.map((level) => (
                <button
                  key={level.id}
                  className={`trust-item${draft.trust === level.id ? " is-active" : ""}`}
                  onClick={() => patch({ trust: level.id })}
                  type="button"
                >
                  <span className="trust-id mono">{level.id}</span>
                  <span className="trust-body">
                    <span className="trust-name">{level.name}</span>
                    <span className="trust-hint">{level.hint}</span>
                  </span>
                </button>
              ))}
            </div>
          </div>
        </Card>

        <Card title="模型" subtitle="留空则读取仓库配置 / 默认值">
          <div className="field">
            <label className="field-label">后端</label>
            <select
              className="input"
              value={draft.backend}
              onChange={(e) => patch({ backend: e.target.value })}
            >
              {BACKENDS.map((b) => (
                <option key={b.id} value={b.id}>
                  {b.name}
                </option>
              ))}
            </select>
          </div>

          <div className="field">
            <label className="field-label">地址</label>
            <input
              className="input mono"
              placeholder="http://127.0.0.1:11434/v1"
              value={draft.backendUrl}
              onChange={(e) => patch({ backendUrl: e.target.value })}
            />
          </div>

          <div className="field">
            <label className="field-label">模型名</label>
            <input
              className="input mono"
              placeholder="跟随配置"
              value={draft.model}
              onChange={(e) => patch({ model: e.target.value })}
            />
          </div>

          <div className="field">
            <label className="field-label">预算上限（CU）</label>
            <input
              className="input"
              inputMode="decimal"
              placeholder="留空用默认"
              value={draft.budget}
              onChange={(e) => patch({ budget: e.target.value })}
            />
            <p className="field-hint">在执行前拦截，不是事后提醒。</p>
          </div>

          <div className="preview-block">
            <span className="label">命令预览</span>
            <code className="preview mono">{previewLine}</code>
          </div>

          <div className="head-actions">
            <Button
              variant="primary"
              icon={<IconSpark size={15} />}
              onClick={() => void test()}
              loading={testing}
              disabled={!draft.repo.trim()}
            >
              测试连接
            </Button>
            <Button icon={<IconSliders size={15} />} onClick={onOpenOverview}>
              打开诊断
            </Button>
          </div>

          {(testError || testResult) && (
            <div className="test-result">
              {testError && (
                <Notice tone="bad" title="测试失败">
                  {testError}
                </Notice>
              )}
              {testResult && (
                <Notice
                  tone={testResult.ok ? "ok" : "warn"}
                  title={testResult.ok ? "环境可用" : `${testResult.problems.length} 个问题`}
                >
                  <div className="tiny">
                    后端 {testResult.backend.kind} · {testResult.backend.url}
                    <br />
                    模型 <code>{testResult.backend.model}</code>
                    {testResult.backend.reachable === false ? " · 不可达" : ""}
                    {testResult.index
                      ? ` · 索引 ${testResult.index.files} 文件`
                      : " · 索引未建立"}
                  </div>
                </Notice>
              )}
            </div>
          )}
        </Card>
      </div>

      <Card title="关于" subtitle="桌面端只做展示与编排">
        <div className="kv-grid">
          <KV k="应用版本" v={version || "—"} mono />
          <KV k="传输" v="stdin 关闭 · stdout 只读 JSONL" />
          <KV k="权限" v="所有确认由 CLI 的 trust 决定" />
          <KV k="数据" v="不额外落盘；设置存在本机 localStorage" />
        </div>
        <div className="about-notes">
          <p>
            这个界面是一个薄壳：概览来自 <code>doctor --json</code>，执行来自{" "}
            <code>run --stream jsonl</code>，会话与成本分别来自{" "}
            <code>sessions --json</code> 与 <code>cost --json</code>。没有演示数据，
            也没有第二份状态。
          </p>
        </div>
      </Card>
    </div>
  );
}
