import { useSyncExternalStore } from "react";

/** Everything the desktop shell needs to invoke the CLI. */
export interface Settings {
  /** Repository the agent operates on. Required. */
  repo: string;
  /** Optional binary override; empty means auto-detect. */
  bin: string;
  /** Empty means "let loom decide from config". */
  model: string;
  backend: string;
  backendUrl: string;
  trust: string;
  budget: string;
}

const KEY = "loom.desktop.settings.v2";

const EMPTY: Settings = {
  repo: "",
  bin: "",
  model: "",
  backend: "",
  backendUrl: "",
  trust: "L2",
  budget: "",
};

function read(): Settings {
  try {
    const raw = localStorage.getItem(KEY);
    if (!raw) return { ...EMPTY };
    const parsed = JSON.parse(raw) as Partial<Settings>;
    return { ...EMPTY, ...parsed };
  } catch {
    return { ...EMPTY };
  }
}

let current: Settings = read();
const listeners = new Set<() => void>();

export function getSettings(): Settings {
  return current;
}

export function updateSettings(patch: Partial<Settings>): void {
  current = { ...current, ...patch };
  try {
    localStorage.setItem(KEY, JSON.stringify(current));
  } catch {
    // Storage can be unavailable; the in-memory value still works for the session.
  }
  for (const fn of listeners) fn();
}

function subscribe(fn: () => void): () => void {
  listeners.add(fn);
  return () => listeners.delete(fn);
}

export function useSettings(): Settings {
  return useSyncExternalStore(subscribe, getSettings, getSettings);
}
