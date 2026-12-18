// The Usage page: agent tokens and what they'd cost, by model, agent, project and day.
// Built from each day's rollup (`models`, `agents` and the per-project `tokens`); days rolled
// up before models were kept carry their totals only.

import type { Tokens, UsageRow } from './api';

/** One local day of agent usage. */
export interface UsageDay {
  date: string;
  tokens: Tokens;
  /** What `tokens` would cost at API prices (models without a price add nothing). */
  cost: number;
  /** Empty on days rolled up before models were kept. */
  models: Record<string, UsageRow>;
  agents: Record<string, UsageRow>;
  projects: { name: string; tokens: Tokens; cost: number }[];
}

export type UsageRange = '7d' | '30d' | '90d' | 'all';

export const usageRanges: { id: UsageRange; label: string; days: number | null }[] = [
  { id: '7d', label: '7 days', days: 7 },
  { id: '30d', label: '30 days', days: 30 },
  { id: '90d', label: '90 days', days: 90 },
  { id: 'all', label: 'All time', days: null }
];

export const isUsageRange = (s: unknown): s is UsageRange => usageRanges.some((r) => r.id === s);

/** The four kinds of token, in the order the page lists them. */
export const tokenKinds: { key: keyof Tokens; label: string }[] = [
  { key: 'input', label: 'Input' },
  { key: 'output', label: 'Output' },
  { key: 'cache_read', label: 'Cache read' },
  { key: 'cache_write', label: 'Cache write' }
];

/** Cheapest per token first: how bars stack (from the base) and how the legend reads. */
export const byPrice: (keyof Tokens)[] = ['cache_read', 'input', 'cache_write', 'output'];

export const noTokens = (): Tokens => ({ input: 0, output: 0, cache_read: 0, cache_write: 0 });
export const tokenTotal = (t: Tokens) => t.input + t.output + t.cache_read + t.cache_write;

export function addTokens(into: Tokens, t: Tokens): Tokens {
  into.input += t.input;
  into.output += t.output;
  into.cache_read += t.cache_read;
  into.cache_write += t.cache_write;
  return into;
}

/** The day with cache reads and writes taken out of every token count. Costs stay whole:
 *  they're one figure per model, priced from all four kinds. */
export function withoutCache(d: UsageDay): UsageDay {
  const strip = (t: Tokens): Tokens => ({ ...t, cache_read: 0, cache_write: 0 });
  const rows = (m: Record<string, UsageRow>) =>
    Object.fromEntries(Object.entries(m).map(([k, r]) => [k, { ...r, tokens: strip(r.tokens) }]));
  return {
    ...d,
    tokens: strip(d.tokens),
    models: rows(d.models),
    agents: rows(d.agents),
    projects: d.projects.map((p) => ({ ...p, tokens: strip(p.tokens) }))
  };
}

/** Share of prompt tokens served from the cache: reads over everything the model was sent. */
export function cacheHitRate(t: Tokens): number | null {
  const sent = t.input + t.cache_read + t.cache_write;
  return sent > 0 ? t.cache_read / sent : null;
}

/** A model, agent or project with its runs and tokens over a range. */
export interface UsageLine {
  key: string;
  label: string;
  runs: number;
  tokens: Tokens;
  total: number;
  /** Null when nothing here has a known price. */
  cost: number | null;
  /** Of every token in the range. */
  share: number;
}

export interface UsageView {
  days: UsageDay[];
  tokens: Tokens;
  total: number;
  runs: number;
  /** At API prices, for the models with a price. */
  cost: number;
  /** Tokens from models without a price, which `cost` leaves out. */
  unpriced: number;
  /** What cache reads saved against the input price; null when no priced model read the cache. */
  saved: number | null;
  hitRate: number | null;
  models: UsageLine[];
  agents: UsageLine[];
  projects: UsageLine[];
  /** Tokens on days rolled up before models were kept, so in no model or agent row. */
  unsplit: number;
}

const sumOrNull = (a: number | null, b: number | null | undefined) =>
  b === null || b === undefined ? a : (a ?? 0) + b;

function lines(
  rows: Iterable<{ key: string; runs: number; tokens: Tokens; cost: number | null }>,
  label: (key: string) => string,
  total: number
): UsageLine[] {
  const by = new Map<string, Omit<UsageLine, 'label' | 'total' | 'share'>>();
  for (const r of rows) {
    const line = by.get(r.key) ?? { key: r.key, runs: 0, tokens: noTokens(), cost: null };
    line.runs += r.runs;
    addTokens(line.tokens, r.tokens);
    line.cost = sumOrNull(line.cost, r.cost);
    by.set(r.key, line);
  }
  return [...by.values()].map((l) => {
    const t = tokenTotal(l.tokens);
    return { ...l, label: label(l.key), total: t, share: total > 0 ? t / total : 0 };
  });
}

/** Everything the Usage page shows for one range of `days` (every day, oldest first). */
export function usageView(all: UsageDay[], range: UsageRange): UsageView {
  const span = usageRanges.find((r) => r.id === range)?.days ?? null;
  const days = span ? all.slice(-span) : all;

  const tokens = noTokens();
  let cost = 0;
  let unsplit = 0;
  for (const d of days) {
    addTokens(tokens, d.tokens);
    cost += d.cost;
    const split = Object.values(d.models).reduce((t, m) => t + tokenTotal(m.tokens), 0);
    unsplit += Math.max(0, tokenTotal(d.tokens) - split);
  }
  const total = tokenTotal(tokens);

  const rowsOf = (pick: (d: UsageDay) => Record<string, UsageRow>) =>
    days.flatMap((d) =>
      Object.entries(pick(d)).map(([key, r]) => ({ key, runs: r.runs, tokens: r.tokens, cost: r.cost_usd }))
    );
  const models = lines(rowsOf((d) => d.models), modelLabel, total);
  const agents = lines(rowsOf((d) => d.agents), agentLabel, total);
  const projects = lines(
    days.flatMap((d) => d.projects.map((p) => ({ key: p.name, runs: 0, tokens: p.tokens, cost: p.cost }))),
    (k) => k,
    total
  ).filter((p) => p.total > 0);

  let saved: number | null = null;
  for (const d of days) for (const m of Object.values(d.models)) saved = sumOrNull(saved, m.cache_saved_usd);

  return {
    days,
    tokens,
    total,
    runs: models.reduce((t, m) => t + m.runs, 0),
    cost,
    unpriced: models.filter((m) => m.cost === null).reduce((t, m) => t + m.total, 0),
    saved,
    hitRate: cacheHitRate(tokens),
    models,
    agents,
    projects,
    unsplit
  };
}

// ---- names -------------------------------------------------------------------------------

const agentNames: Record<string, string> = {
  claude_code: 'Claude Code',
  codex: 'Codex',
  cursor_agent: 'Cursor',
  antigravity_agent: 'Antigravity',
  gemini_cli: 'Gemini CLI',
  copilot: 'Copilot',
  zed_agent: 'Zed',
  opencode: 'OpenCode'
};

/** `claude_code` -> `Claude Code`; a source the app doesn't know keeps its key. */
export const agentLabel = (key: string) => agentNames[key] ?? key;

/** How a model family is written, where plain capitals would get it wrong. */
const brands: Record<string, string> = { gpt: 'GPT', deepseek: 'DeepSeek', glm: 'GLM', qwen: 'Qwen', xai: 'xAI' };

/**
 * A model id as people say it: `claude-opus-5-5-20261101[1m]` -> `Opus 5.5 · 1M`,
 * `gpt-6.2-sol` -> `GPT-6.2 Sol`, `deepseek-v4.1-flash-free` -> `DeepSeek V4.1 Flash Free`.
 */
export function modelLabel(id: string): string {
  if (id === 'unknown') return 'Not reported';
  const raw = id.trim();
  const m = /^claude-([a-z]+)-(\d+)(?:-(\d{1,2}))?(?=$|-|\[)(?:-\d{8})?(\[1m\])?$/i.exec(raw);
  if (m) {
    const [, family, major, minor, long] = m;
    const name = `${family[0].toUpperCase()}${family.slice(1).toLowerCase()} ${major}${minor ? `.${minor}` : ''}`;
    return long ? `${name} · 1M` : name;
  }
  // Drop a provider prefix (`openai/gpt-6`) and a trailing date.
  const words = (raw.split('/').pop() ?? raw).replace(/-\d{8}$/, '').split(/[-_\s]+/).filter(Boolean);
  if (!words.length) return raw;
  const word = (w: string) => brands[w.toLowerCase()] ?? `${w[0].toUpperCase()}${w.slice(1)}`;
  const [first, ...rest] = words;
  // GPT keeps its version joined on: GPT-6.2.
  if (first.toLowerCase() === 'gpt' && rest[0] && /^\d/.test(rest[0])) {
    return [`GPT-${rest[0]}`, ...rest.slice(1).map(word)].join(' ');
  }
  return [first, ...rest].map(word).join(' ');
}

// ---- formatting --------------------------------------------------------------------------

/** `3_412_000` -> `3.4M`, `48_200` -> `48.2K`, `912` -> `912`. */
export function compactTokens(n: number): string {
  const one = (v: number) => (v >= 100 ? Math.round(v).toString() : v.toFixed(1).replace(/\.0$/, ''));
  if (n >= 1e9) return `${one(n / 1e9)}B`;
  if (n >= 1e6) return `${one(n / 1e6)}M`;
  if (n >= 1e3) return `${one(n / 1e3)}K`;
  return String(Math.round(n));
}

export const exact = (n: number) => Math.round(n).toLocaleString('en-US');

/** API dollars; null (no known price) shows as a dash, never `$0`. */
export function usd(v: number | null): string {
  if (v === null) return '–';
  if (v > 0 && v < 0.01) return '<$0.01';
  if (v < 100) return `$${v.toFixed(2)}`;
  return `$${Math.round(v).toLocaleString('en-US')}`;
}

export const percent = (v: number | null, digits = 0) => (v === null ? '–' : `${(v * 100).toFixed(digits)}%`);
