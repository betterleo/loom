import { useEffect, useRef, useState } from "react";

import "./App.css";
import { useSettings } from "./lib/settings";
import { inTauri } from "./lib/loom";
import type { Page } from "./types";
import { IconClock, IconFolder, IconSpark, NavIcon, type NavId } from "./components/icons";
import { Pill } from "./components/ui";
import Overview from "./pages/Overview";
import Run from "./pages/Run";
import Sessions from "./pages/Sessions";
import Cost from "./pages/Cost";
import SettingsPage from "./pages/Settings";

const NAV: { id: NavId; label: string; hint: string }[] = [
  { id: "overview", label: "概览", hint: "环境与就绪度" },
  { id: "run", label: "执行", hint: "计划与实时事件" },
  { id: "sessions", label: "会话", hint: "轨迹与续跑" },
  { id: "cost", label: "成本", hint: "预算与分解" },
  { id: "settings", label: "设置", hint: "仓库与信任" },
];

export default function App() {
  const settings = useSettings();
  const [page, setPage] = useState<Page>("overview");
  const [selectedSession, setSelectedSession] = useState<string | null>(null);
  const [resumeTarget, setResumeTarget] = useState<string | null>(null);
  const prevRepo = useRef(settings.repo);

  useEffect(() => {
    if (prevRepo.current !== settings.repo) {
      prevRepo.current = settings.repo;
      setSelectedSession(null);
    }
  }, [settings.repo]);

  const openSession = (id: string) => {
    setSelectedSession(id);
    setPage("sessions");
  };

  const resumeSession = (id: string) => {
    setResumeTarget(id);
    setPage("run");
  };

  const repoName = settings.repo.trim().split(/[\\/]/).filter(Boolean).pop();

  return (
    <div className="app">
      <div className="titlebar" data-tauri-drag-region />
      <aside className="rail">
        <div className="brand" data-tauri-drag-region>
          <span className="brand-mark" aria-hidden>
            <span className="thread t1" />
            <span className="thread t2" />
            <span className="thread t3" />
          </span>
          <span className="brand-copy">
            <span className="brand-name">Loom</span>
            <span className="brand-sub">本地编程智能体</span>
          </span>
        </div>

        <nav className="nav">
          {NAV.map((item) => (
            <button
              key={item.id}
              className={`nav-item${page === item.id ? " is-active" : ""}`}
              onClick={() => setPage(item.id)}
              title={item.hint}
            >
              <span className="nav-icon">
                <NavIcon id={item.id} />
              </span>
              <span className="nav-copy">
                <span className="nav-label">{item.label}</span>
                <span className="nav-hint">{item.hint}</span>
              </span>
            </button>
          ))}
        </nav>

        <div className="rail-foot">
          <button className="repo-card" onClick={() => setPage("settings")} title={settings.repo}>
            <span className="repo-icon">
              <IconFolder size={15} />
            </span>
            <span className="repo-copy">
              <span className="repo-name">
                {repoName || "未选择仓库"}
              </span>
              <span className="repo-path mono">{settings.repo || "到设置里选择"}</span>
            </span>
          </button>
          <div className="rail-meta">
            <Pill tone={settings.repo.trim() ? "accent" : "muted"} dot>
              {settings.trust || "L2"}
            </Pill>
            <span className={`engine-dot ${inTauri ? "on" : "off"}`} title={
              inTauri ? "Tauri 桥已连接" : "浏览器预览：无桌面桥"
            } />
          </div>
          <p className="rail-note">
            <IconClock size={11} />
            先计划 · 再执行 · 可撤销
          </p>
        </div>
      </aside>

      <main className="main">
        {page === "overview" && (
          <Overview
            settings={settings}
            onOpenSettings={() => setPage("settings")}
            onOpenCost={() => setPage("cost")}
          />
        )}
        {page === "run" && (
          <Run
            settings={settings}
            initialResume={resumeTarget}
            onConsumedResume={() => setResumeTarget(null)}
            onOpenSession={openSession}
          />
        )}
        {page === "sessions" && (
          <Sessions
            settings={settings}
            selectedId={selectedSession}
            onSelect={setSelectedSession}
            onResume={resumeSession}
          />
        )}
        {page === "cost" && (
          <Cost settings={settings} onOpenSession={openSession} />
        )}
        {page === "settings" && (
          <SettingsPage
            settings={settings}
            onOpenOverview={() => setPage("overview")}
          />
        )}

        <footer className="app-foot">
          <span>
            Loom Desktop <span className="mono text-muted">0.1.0</span>
          </span>
          <span className="foot-hint">
            <IconSpark size={12} /> 所有事实来自 loom 的机器可读输出
          </span>
        </footer>
      </main>
    </div>
  );
}
