export interface PlanStep {
  id: string;
  goal: string;
  files: string[];
  verify: string[];
  estimated_cu: number;
  writes: boolean;
  idempotent: boolean;
}

export interface Plan {
  id: string;
  task: string;
  estimated_cu: number;
  confirmed: boolean;
  steps: PlanStep[];
}

export interface StepOutcome {
  step_id: string;
  goal: string;
  status: string;
  rounds: number;
  cu: number;
  duration_ms: number;
  changed: string[];
  checkpoint: string | null;
  summary: string;
  message: string | null;
  verification?: unknown;
}

export interface CostEntry {
  event_id: string;
  kind: string;
  label: string;
  cu: number;
  tokens_in: number;
  tokens_out: number;
  seconds: number;
  peak_mem_mb?: number;
}

export interface CostReport {
  entries: CostEntry[];
  total_cu: number;
}

export interface RunResult {
  type: "result";
  session: string;
  plan_id: string;
  task: string;
  plan?: Plan;
  exit_code: number;
  status: string;
  elapsed_ms?: number;
  spent_cu?: number;
  summary?: { total: number; completed: number; failed: number };
  cost?: CostReport;
  outcomes?: StepOutcome[];
  repo?: string;
  model?: string;
  trust?: string;
  budget?: number;
  report_path?: string | null;
  error?: string;
}

export interface LoomEvent {
  type: "event";
  seq: number;
  kind: string;
  at: string;
  payload: Record<string, unknown>;
}

export interface StreamPlan {
  type: "plan";
  session: string;
  plan: Plan;
  plan_path?: string;
  resumed?: boolean;
  dry_run?: boolean;
  exit_code?: number;
}

export interface StreamSession {
  type: "session";
  session: string;
  repo: string;
  model: string;
  trust: string;
  budget: number;
  resumed?: boolean;
}

export interface SessionRow {
  id: string;
  parent_id: string | null;
  repo_path: string;
  model: string;
  trust_level: string;
  budget: number;
  status: string;
  name: string | null;
  started_at: string;
  ended_at: string | null;
  usage_cu?: number;
  event_total?: number;
  events?: LoomEvent[];
}

export interface DirCheck {
  path: string;
  ok: boolean;
}

export interface DoctorReport {
  repo: string;
  git: boolean;
  dirs: Record<string, DirCheck>;
  pending_transactions: number;
  transactions_rolled_back: number;
  backend: {
    kind: string;
    url: string;
    model: string;
    concurrency: number;
    offline: boolean;
    reachable: boolean | null;
    model_found: boolean | null;
    model_count: number;
    error: string | null;
  };
  index: { files: number; symbols: number; refs: number; bytes: number } | null;
  context_ratio: number;
  context_ratio_valid: boolean;
  checks: number;
  problems: string[];
  ok: boolean;
}

export interface TrustReport {
  level: string;
  name: string;
  actions: Record<string, string>;
  command_whitelist: string[];
  remote: {
    enabled: boolean;
    domains: string[];
    repos: string[];
    branches: string[];
    allow_protected_branch: boolean;
  };
}

export interface CostAll {
  sessions: number;
  total_cu: number;
  by_kind: Record<string, number> | [string, number][];
}

export interface CostSession {
  session: string;
  budget: number;
  total_cu: number;
  remaining: number;
  by_kind: Record<string, number> | [string, number][];
}

export interface CommandResult {
  code: number;
  stdout: string;
  stderr: string;
  bin: string;
}

export interface LineEvent {
  run_id: string;
  stream: "stdout" | "stderr";
  line: string;
}

export interface ExitEvent {
  run_id: string;
  code: number | null;
}

export type Page = "overview" | "run" | "sessions" | "cost" | "settings";
