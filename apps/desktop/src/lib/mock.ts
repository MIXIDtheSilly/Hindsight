// Demo data for everything the daemon can't serve yet. Numbers and names are made up.
// In the app, any card fed from here shows a "Sample" tag (see `live.ts`).

import type { LogDay, LogEntry, ProjectDayRow, ProjectDetail } from './dashboard';
import type { Tokens, UsageRow } from './api';
import type { UsageDay } from './usage';

const H = 3600;
const M = 60;

// ---- today ----------------------------------------------------------------------------------

export interface Session {
  /** `HH:MM`, local time. */
  start: string;
  end: string;
  /** Counted = you were paying attention. Not counted = the agent ran with nobody there. */
  counted: boolean;
  task: string;
  project: string | null;
  prompts: number;
  /** Seconds that count inside the block, when it spans short gaps. Defaults to its length. */
  seconds?: number;
}

export interface Marker {
  at: string;
  kind: 'checkin' | 'commit';
  label: string;
}

export const today = {
  date: '2026-11-21',
  countedSeconds: 5 * H + 25 * M,
  awaySeconds: 1 * H + 5 * M,
  handSeconds: 2 * H + 13 * M,
  aiSeconds: 3 * H + 12 * M,
  checkins: 3,
  /** The "now" line on the timeline. */
  now: '17:40',
  sessions: [
    { start: '09:10', end: '10:05', counted: true, task: 'Daemon CLI', project: 'hindsight', prompts: 3 },
    { start: '10:05', end: '10:30', counted: false, task: 'Daemon CLI', project: 'hindsight', prompts: 0 },
    { start: '10:40', end: '12:30', counted: true, task: 'Sync loop refactor', project: 'hindsight', prompts: 5 },
    { start: '14:00', end: '15:20', counted: true, task: 'Move storage to sqlx', project: 'hindsight', prompts: 3 },
    { start: '15:20', end: '16:00', counted: false, task: 'Move storage to sqlx', project: 'hindsight', prompts: 0 },
    { start: '16:10', end: '17:30', counted: true, task: 'Tray menu', project: 'byte-sprites', prompts: 3 }
  ] satisfies Session[],
  markers: [
    { at: '10:52', kind: 'checkin', label: 'Check-in' },
    { at: '12:25', kind: 'commit', label: 'Commit: sync loop batches' },
    { at: '14:18', kind: 'checkin', label: 'Check-in' },
    { at: '16:30', kind: 'checkin', label: 'Check-in' },
    { at: '17:25', kind: 'commit', label: 'Commit: tray menu' }
  ] satisfies Marker[],
  stats: { prompts: 14, diffsReviewed: 9, checkins: 3, commits: 2, agentSeconds: 5 * H + 10 * M }
};

export const week = {
  period: '16–21 November',
  countedSeconds: 21 * H + 50 * M,
  vsLastWeekSeconds: 2 * H + 10 * M,
  streakDays: 9,
  bestStreakDays: 14
};

export const byte = {
  line: 'You reprompted 30% less than yesterday. Good steering.',
  notes: [
    { at: '10:52', text: 'Agent is refactoring the sync loop. Told it to keep the batch size.' },
    { at: '14:18', text: 'It picked the wrong SQLite crate. Switched it to sqlx.' },
    { at: '16:30', text: 'Tray menu works. Popup still flickers on Windows.' }
  ]
};

// ---- projects -------------------------------------------------------------------------------

/** One project, everything since tracking started (built in `dashboard.ts`). */
export interface Project {
  name: string;
  /** Its top two languages and main tool. */
  stack: string[];
  /** Effort (Hands-on + Watching) since tracking started. */
  totalSeconds: number;
  /** Effort in the last 7 days, today included. */
  weekSeconds: number;
  todaySeconds: number;
  /** Counted minutes per week, oldest first, the last week ending today. Every project shares
   *  the same weeks, so the rows line up into one timeline. */
  weeks: number[];
  /** Share of effort that was Hands-on (prompting, reviewing, typing), 0..100. The rest is Watching. */
  handShare: number;
  /** AI-written lines still in the repo a week later, 0..100. */
  keptAi: number | null;
  reprompts: number | null;
  /** Days with counted time. */
  activeDays: number;
  /** First day with counted time. */
  firstDate: string | null;
  /** Unix ms of the last thing recorded. */
  lastTs: number | null;
  lastActive: string;
}

/** The sample projects the preview's history is made from. Older ones carry the window of days
 *  (counted back from today) they were worked on. */
interface SampleProject {
  name: string;
  countedSeconds: number;
  /** Counted minutes per day, oldest first, ending today. */
  last7: number[];
  handShare: number;
  keptAi: number;
  reprompts: number;
  /** Worked on from this many days ago... */
  from?: number;
  /** ...until this many days ago. */
  until?: number;
}

const sampleProjects: SampleProject[] = [
  {
    name: 'hindsight',
    countedSeconds: 13 * H + 20 * M,
    last7: [95, 140, 0, 165, 125, 60, 215],
    handShare: 35,
    keptAi: 81,
    reprompts: 1.9
  },
  {
    name: 'byte-sprites',
    countedSeconds: 3 * H + 10 * M,
    last7: [0, 60, 0, 0, 70, 60, 80],
    handShare: 88,
    keptAi: 74,
    reprompts: 1.2
  },
  {
    name: 'portfolio-site',
    countedSeconds: 3 * H,
    last7: [100, 0, 0, 80, 0, 0, 0],
    handShare: 20,
    keptAi: 62,
    reprompts: 3.4
  },
  {
    name: 'arcade-bot',
    countedSeconds: 1 * H + 30 * M,
    last7: [0, 0, 50, 40, 0, 0, 0],
    handShare: 52,
    keptAi: 70,
    reprompts: 2.2
  },
  {
    name: 'dotfiles',
    countedSeconds: 50 * M,
    last7: [0, 0, 0, 0, 0, 50, 0],
    handShare: 100,
    keptAi: 0,
    reprompts: 0
  }
];

const zero7 = [0, 0, 0, 0, 0, 0, 0];
const older = (name: string, handShare: number, keptAi: number, reprompts: number, from: number, until: number): SampleProject => ({
  name, countedSeconds: 0, last7: zero7, handShare, keptAi, reprompts, from, until
});
sampleProjects.push(
  older('advent-2026', 70, 66, 1.6, 26, 8),
  older('chip8-emulator', 82, 71, 1.4, 60, 31),
  older('weather-widget', 30, 58, 2.8, 48, 36),
  older('raytracer', 64, 77, 1.7, 110, 64),
  older('recipe-app', 25, 55, 3.1, 95, 70),
  older('game-jam-entry', 45, 60, 2.5, 88, 82),
  older('cli-todo', 58, 80, 1.3, 130, 104),
  older('nixos-config', 96, 90, 0.8, 150, 120),
  older('leetcode', 100, 0, 0, 170, 140),
  older('ml-notebook', 35, 49, 3.6, 160, 133),
  older('discord-quiz-bot', 40, 63, 2.4, 176, 150)
);

/** Every sample project's name, recent ones first. */
export const projectNames = sampleProjects.map((p) => p.name);

// ---- recaps ---------------------------------------------------------------------------------

export interface DayRecap {
  date: string;
  handSeconds: number;
  aiSeconds: number;
  awaySeconds: number;
  checkins: number;
  /** Projects with counted time that day, most first. */
  projects: { name: string; seconds: number }[];
  summary: string;
}

export const summaries = [
  'Moved storage to sqlx and fixed the sync loop. Byte caught one wrong crate choice.',
  'Mostly hand coding on sprites. Short agent runs for the export script.',
  'Long review session on the tray menu. Two commits, both kept.',
  'Quiet day. A little portfolio copy and a dependency bump.',
  'Agent-heavy day on the daemon CLI. You steered it back twice.',
  'Paired with the agent on tests. Coverage up, reprompts down.',
  'Planning and research. Most time was reading docs on allowlisted sites.'
];
// minutes of hands-on / watching / unattended per day, repeating
const pattern: [number, number, number][] = [
  [133, 192, 65], [150, 40, 10], [60, 170, 45], [35, 20, 0],
  [70, 210, 80], [90, 140, 30], [0, 0, 0], [120, 95, 20],
  [45, 160, 55], [100, 60, 5], [0, 0, 0], [80, 130, 40],
  [140, 90, 15], [55, 75, 25]
];

const iso = (date: Date) =>
  `${date.getFullYear()}-${String(date.getMonth() + 1).padStart(2, '0')}-${String(date.getDate()).padStart(2, '0')}`;

// ---- home: everything since tracking started --------------------------------------------------

export const trackingSince = '2026-06-01';

export interface DayActivity {
  date: string;
  /** Seconds of Hands-on, Watching and Unattended time (never counted). */
  hand: number;
  ai: number;
  away: number;
}

/** Deterministic 0..1 noise, so the sample calendar looks the same on every load. */
function noise(n: number): number {
  const x = Math.sin(n * 12.9898 + 78.233) * 43758.5453;
  return x - Math.floor(x);
}

/** Every day from `trackingSince` to `endIso`, oldest first. */
export function activity(endIso: string): DayActivity[] {
  const [y, m, d] = endIso.split('-').map(Number);
  const [sy, sm, sd] = trackingSince.split('-').map(Number);
  const days = Math.round((new Date(y, m - 1, d).getTime() - new Date(sy, sm - 1, sd).getTime()) / 86_400_000) + 1;
  const out: DayActivity[] = [];
  for (let i = days - 1; i >= 0; i--) {
    const date = new Date(y, m - 1, d - i);
    let hand = 0;
    let ai = 0;
    let away = 0;
    if (i < pattern.length) {
      [hand, ai, away] = pattern[i];
    } else {
      const weekend = date.getDay() === 0 || date.getDay() === 6;
      if (noise(i) >= (weekend ? 0.4 : 0.14)) {
        const ramp = 0.45 + 0.55 * (1 - i / days); // busier lately
        const total = Math.round((30 + noise(i + 500) * 240) * ramp);
        hand = Math.round(total * (0.25 + noise(i + 900) * 0.5));
        ai = total - hand;
        away = Math.round(ai * noise(i + 1300) * 0.4);
      }
    }
    out.push({ date: iso(date), hand: hand * M, ai: ai * M, away: away * M });
  }
  return out;
}

export type Range = '7d' | '30d' | 'all';

export const ranges: { id: Range; label: string; days: number | null }[] = [
  { id: '7d', label: '7 days', days: 7 },
  { id: '30d', label: '30 days', days: 30 },
  { id: 'all', label: 'All time', days: null }
];

/** [name, share of effort in %, share of that which was Hands-on in %]. */
type Mix = [string, number, number][];

const projectMix: Record<Exclude<Range, '7d'>, Mix> = {
  '30d': [
    ['hindsight', 52, 38],
    ['byte-sprites', 16, 84],
    ['portfolio-site', 13, 24],
    ['arcade-bot', 10, 55],
    ['dotfiles', 5, 100],
    ['advent-2026', 4, 70]
  ],
  all: [
    ['hindsight', 38, 40],
    ['portfolio-site', 17, 30],
    ['arcade-bot', 14, 58],
    ['byte-sprites', 12, 82],
    ['game-jam', 9, 47],
    ['dotfiles', 4, 100],
    ['advent-2026', 3, 70],
    ['notes-cli', 3, 61]
  ]
};

const languageMix: Record<Range, [string, number][]> = {
  '7d': [['Rust', 52], ['TypeScript', 18], ['Svelte', 14], ['Python', 7], ['Astro', 6], ['Lua', 3]],
  '30d': [['Rust', 46], ['TypeScript', 21], ['Svelte', 15], ['Python', 9], ['Astro', 6], ['Lua', 3]],
  all: [['Rust', 37], ['TypeScript', 24], ['Python', 15], ['Svelte', 12], ['Astro', 8], ['Lua', 4]]
};

const toolMix: Record<Range, [string, number][]> = {
  '7d': [['Claude Code', 61], ['VS Code', 29], ['Terminal', 7], ['Neovim', 3]],
  '30d': [['Claude Code', 57], ['VS Code', 32], ['Terminal', 7], ['Neovim', 4]],
  all: [['Claude Code', 49], ['VS Code', 38], ['Terminal', 8], ['Neovim', 5]]
};

const steering: Record<
  Range,
  { reprompts: number; repromptsBefore: number; keptAi: number; checkins: number; ownCode: number; rework: number; fixLoops: number }
> = {
  '7d': { reprompts: 2.1, repromptsBefore: 2.9, keptAi: 78, checkins: 21, ownCode: 34, rework: 17, fixLoops: 9 },
  '30d': { reprompts: 2.5, repromptsBefore: 3.3, keptAi: 74, checkins: 84, ownCode: 29, rework: 61, fixLoops: 33 },
  all: { reprompts: 2.8, repromptsBefore: 4.6, keptAi: 71, checkins: 402, ownCode: 31, rework: 288, fixLoops: 140 }
};

const tokenUse: Record<Range, { total: string; apiPrice: string; paid: string }> = {
  '7d': { total: '3.4M', apiPrice: '$61', paid: '$9' },
  '30d': { total: '13.8M', apiPrice: '$246', paid: '$20' },
  all: { total: '71M', apiPrice: '$1,270', paid: '$118' }
};

export interface Share {
  name: string;
  seconds: number;
  /** The row for time that isn't in any of the others (see `withOther`). */
  other?: boolean;
}

/** Everything the Home page shows for one range, built from `activity()` so the numbers add up. */
export function overview(range: Range, endIso: string) {
  const all = activity(endIso);
  const span = ranges.find((r) => r.id === range)?.days ?? null;
  const days = span ? all.slice(-span) : all;

  const hand = days.reduce((t, d) => t + d.hand, 0);
  const ai = days.reduce((t, d) => t + d.ai, 0);
  const away = days.reduce((t, d) => t + d.away, 0);
  const counted = hand + ai;
  const active = days.filter((d) => d.hand + d.ai > 0);
  const best = days.reduce((b, d) => (d.hand + d.ai > b.hand + b.ai ? d : b), days[0]);

  const projectRows =
    range === '7d'
      ? sampleProjects.filter((p) => p.countedSeconds > 0).map((p) => {
          const h = Math.round((p.countedSeconds * p.handShare) / 100);
          return { name: p.name, hand: h, ai: p.countedSeconds - h };
        })
      : projectMix[range].map(([name, share, effort]) => {
          const total = (counted * share) / 100;
          return { name, hand: Math.round((total * effort) / 100), ai: Math.round((total * (100 - effort)) / 100) };
        });

  const shares = (mix: [string, number][]): Share[] =>
    mix.map(([name, pct]) => ({ name, seconds: Math.round((counted * pct) / 100) }));

  return {
    days,
    hand,
    ai,
    away,
    counted,
    activeDays: active.length,
    bestDay: best,
    projects: projectRows,
    languages: shares(languageMix[range]),
    tools: shares(toolMix[range]),
    steering: steering[range],
    tokens: tokenUse[range]
  };
}

/** Days in a row with counted time, ending today, and the longest run ever. */
export function streaks(days: DayActivity[]): { current: number; best: number } {
  let best = 0;
  let run = 0;
  for (const d of days) {
    run = d.hand + d.ai > 0 ? run + 1 : 0;
    best = Math.max(best, run);
  }
  return { current: run, best };
}

// ---- snapshots ------------------------------------------------------------------------------

export interface Snapshot {
  date: string;
  at: string;
  /** Epoch ms. */
  ts: number;
  project: string;
  branch: string;
  commit: string;
  filesChanged: number;
  window: string;
  /** The picture's name (its time) when this computer has one; a `/` path in the preview. */
  picture: string | null;
}

const at = (date: string, time: string) => new Date(`${date}T${time}:00`).getTime();

export const snapshots: Snapshot[] = [
  { date: '2026-11-21', at: '16:44', ts: at('2026-11-21', '16:44'), project: 'byte-sprites', branch: 'tray-menu', commit: '9f3c2ab', filesChanged: 4, window: '16:10–17:30', picture: '/preview/snapshot-1.jpg' },
  { date: '2026-11-21', at: '11:58', ts: at('2026-11-21', '11:58'), project: 'hindsight', branch: 'sync-loop', commit: 'e41d07c', filesChanged: 7, window: '10:40–12:30', picture: '/preview/snapshot-2.jpg' },
  { date: '2026-11-20', at: '15:12', ts: at('2026-11-20', '15:12'), project: 'hindsight', branch: 'main', commit: '0263af0', filesChanged: 3, window: '14:05–15:40', picture: '/preview/snapshot-3.jpg' },
  { date: '2026-11-20', at: '10:31', ts: at('2026-11-20', '10:31'), project: 'hindsight', branch: 'recap-cards', commit: 'b7d2e90', filesChanged: 0, window: '09:50–11:15', picture: '/preview/snapshot-4.jpg' },
  { date: '2026-11-19', at: '17:05', ts: at('2026-11-19', '17:05'), project: 'byte-sprites', branch: 'idle-blink', commit: 'c03a9d1', filesChanged: 1, window: '16:20–17:40', picture: '/preview/snapshot-2.jpg' },
  { date: '2026-11-19', at: '13:40', ts: at('2026-11-19', '13:40'), project: 'hindsight', branch: 'snapshots', commit: '71fe0b2', filesChanged: 5, window: '12:55–14:10', picture: '/preview/snapshot-1.jpg' },
  { date: '2026-11-18', at: '19:30', ts: at('2026-11-18', '19:30'), project: 'portfolio-site', branch: 'copy', commit: '5b8e1f4', filesChanged: 2, window: '18:50–19:45', picture: null },
  { date: '2026-11-18', at: '15:22', ts: at('2026-11-18', '15:22'), project: 'hindsight', branch: 'main', commit: 'a90c4e7', filesChanged: 0, window: '14:30–16:00', picture: '/preview/snapshot-3.jpg' },
  { date: '2026-11-17', at: '21:10', ts: at('2026-11-17', '21:10'), project: 'rust-raytracer', branch: 'bvh', commit: '3d6b8f0', filesChanged: 6, window: '20:15–21:40', picture: '/preview/snapshot-4.jpg' },
  { date: '2026-11-16', at: '11:48', ts: at('2026-11-16', '11:48'), project: 'byte-sprites', branch: 'main', commit: '88e21c5', filesChanged: 0, window: '11:00–12:20', picture: null },
  { date: '2026-11-15', at: '16:02', ts: at('2026-11-15', '16:02'), project: 'advent-of-code', branch: 'day-14', commit: 'f4417aa', filesChanged: 1, window: '15:30–16:30', picture: '/preview/snapshot-2.jpg' },
  { date: '2026-11-14', at: '10:15', ts: at('2026-11-14', '10:15'), project: 'dotfiles', branch: 'main', commit: '0be93d2', filesChanged: 2, window: '09:45–10:30', picture: null },
  { date: '2026-11-13', at: '20:36', ts: at('2026-11-13', '20:36'), project: 'weather-bot', branch: 'slack-cmds', commit: '6ac7d31', filesChanged: 3, window: '19:50–21:00', picture: '/preview/snapshot-4.jpg' },
  { date: '2026-11-12', at: '14:55', ts: at('2026-11-12', '14:55'), project: 'hackathon-site', branch: 'schedule', commit: '2c8f6e9', filesChanged: 4, window: '14:00–15:30', picture: '/preview/snapshot-3.jpg' }
];

// ---- settings -------------------------------------------------------------------------------

export const connections = [
  { name: 'Claude Code', detail: 'Hooks installed', connected: true },
  { name: 'VS Code', detail: 'Typing and diff review', connected: true }
];

/** Today's recap as the daemon returns it, for the browser preview. */
export const recapToday = {
  date: today.date,
  human_seconds: today.handSeconds,
  ai_assisted_seconds: today.aiSeconds,
  unattended_seconds: today.awaySeconds,
  checkins: today.checkins,
  projects: [
    { project: 'hindsight', human_seconds: 90 * M, ai_assisted_seconds: 145 * M, unattended_seconds: 65 * M },
    { project: 'byte-sprites', human_seconds: 43 * M, ai_assisted_seconds: 37 * M, unattended_seconds: 0 },
    { project: null, human_seconds: 0, ai_assisted_seconds: 10 * M, unattended_seconds: 0 }
  ]
};

// ---- one project ----------------------------------------------------------------------------

/** Per project: share of a busy day it takes, languages and tools in %. */
const projectTraits: Record<string, { weight: number; languages: [string, number][]; tools: [string, number][] }> = {
  hindsight: {
    weight: 0.5,
    languages: [['Rust', 68], ['TypeScript', 17], ['Svelte', 15]],
    tools: [['Claude Code', 66], ['VS Code', 29], ['Terminal', 5]]
  },
  'byte-sprites': {
    weight: 0.18,
    languages: [['Svelte', 64], ['TypeScript', 30], ['CSS', 6]],
    tools: [['VS Code', 81], ['Claude Code', 19]]
  },
  'portfolio-site': {
    weight: 0.16,
    languages: [['Astro', 58], ['TypeScript', 24], ['CSS', 18]],
    tools: [['Claude Code', 72], ['VS Code', 28]]
  },
  'arcade-bot': {
    weight: 0.12,
    languages: [['Python', 94], ['TOML', 6]],
    tools: [['Claude Code', 58], ['Terminal', 30], ['VS Code', 12]]
  },
  dotfiles: {
    weight: 0.05,
    languages: [['Lua', 88], ['Shell', 12]],
    tools: [['Neovim', 70], ['VS Code', 30]]
  },
  'advent-2026': { weight: 0, languages: [['Python', 100]], tools: [['VS Code', 80], ['Claude Code', 20]] },
  'chip8-emulator': { weight: 0, languages: [['C', 86], ['Makefile', 14]], tools: [['Neovim', 75], ['Claude Code', 25]] },
  'weather-widget': { weight: 0, languages: [['TypeScript', 62], ['CSS', 38]], tools: [['Claude Code', 70], ['VS Code', 30]] },
  raytracer: { weight: 0, languages: [['Rust', 92], ['WGSL', 8]], tools: [['VS Code', 60], ['Claude Code', 40]] },
  'recipe-app': { weight: 0, languages: [['Kotlin', 80], ['XML', 20]], tools: [['Claude Code', 75], ['Terminal', 25]] },
  'game-jam-entry': { weight: 0, languages: [['GDScript', 90], ['Shell', 10]], tools: [['Claude Code', 55], ['VS Code', 45]] },
  'cli-todo': { weight: 0, languages: [['Go', 100]], tools: [['VS Code', 65], ['Claude Code', 35]] },
  'nixos-config': { weight: 0, languages: [['Nix', 100]], tools: [['Neovim', 100]] },
  leetcode: { weight: 0, languages: [['Python', 70], ['C++', 30]], tools: [['VS Code', 100]] },
  'ml-notebook': { weight: 0, languages: [['Python', 100]], tools: [['Claude Code', 70], ['VS Code', 30]] },
  'discord-quiz-bot': { weight: 0, languages: [['TypeScript', 100]], tools: [['Claude Code', 60], ['VS Code', 40]] }
};

const fallbackTraits = (i: number) => ({
  weight: 0,
  languages: [['TypeScript', 100]] as [string, number][],
  tools: [[i % 2 ? 'VS Code' : 'Claude Code', 100]] as [string, number][]
});

const sampleNotes = [
  'Told it to keep the public API as it is and only touch the internals.',
  'It reached for a new dependency. Asked it to use what we already have.',
  'Tests pass, but the error messages need a second look.',
  'Good run. Reviewed every diff before accepting.',
  'Stopped it halfway: it was rewriting files it didn’t need to.'
];

const hex = (n: number) => Math.floor(noise(n) * 0xfffffff).toString(16).padStart(7, '0').slice(0, 7);
const clock = (min: number) => `${String(Math.floor(min / 60)).padStart(2, '0')}:${String(min % 60).padStart(2, '0')}`;

function clockToMin(hhmm: string): number {
  const [h, m] = hhmm.split(':').map(Number);
  return h * 60 + m;
}

function localDay(isoDate: string): number {
  const [y, m, d] = isoDate.split('-').map(Number);
  return new Date(y, m - 1, d).getTime();
}

/** A sample project's whole history, so its page can be designed without a daemon. */
export function projectDetail(name: string, endIso: string): ProjectDetail | null {
  const pi = sampleProjects.findIndex((p) => p.name === name);
  const traits = projectTraits[name] ?? fallbackTraits(pi);
  if (pi < 0) return null;
  const meta = sampleProjects[pi];
  const all = activity(endIso);
  const n = all.length;

  const days: ProjectDayRow[] = all.map((d, i) => {
    const back = n - 1 - i; // 0 = today
    const seed = i * 31 + pi * 977;
    let minutes = 0;
    if (meta.from !== undefined && (back > meta.from || back < (meta.until ?? 0))) minutes = 0;
    else if (back < 7) minutes = meta.last7[6 - back];
    else if (meta.from !== undefined && d.hand + d.ai > 0 && noise(seed) < 0.75)
      minutes = Math.round(((d.hand + d.ai) / 60) * (0.35 + noise(seed + 1) * 0.5));
    else if (d.hand + d.ai > 0 && noise(seed) < traits.weight * 1.7)
      minutes = Math.round(((d.hand + d.ai) / 60) * Math.min(1, traits.weight * (1.2 + noise(seed + 1))));
    const base: ProjectDayRow = {
      date: d.date,
      project: name,
      hand: 0,
      ai: 0,
      away: 0,
      prompts: 0,
      tasks: 0,
      reprompts: 0,
      commits: 0,
      languages: {},
      tools: {},
      last_ts: null,
      ai_lines_checked: 0,
      ai_lines_kept: 0,
      rework_rounds: 0,
      agent_lines: 0,
      own_lines: 0,
      tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0 },
      cost_usd: 0,
      checkins: 0,
      dayCost: 0
    };
    if (minutes === 0) return base;
    const hand = Math.round((minutes * meta.handShare) / 100) * M;
    const ai = minutes * M - hand;
    const tasks = ai ? Math.max(1, Math.round(ai / 60 / 35)) : 0;
    const commits = Math.round(noise(seed + 2) * 2.4 + (minutes > 90 ? 1 : 0));
    const lines = commits * Math.round(30 + noise(seed + 3) * 140);
    const checked = Math.round((ai / 60) * 2.5);
    // Tokens follow the time the agent worked; priced roughly like an Opus-class model.
    const aiMin = ai / 60;
    const tokens = {
      input: Math.round(aiMin * 320),
      output: Math.round(aiMin * 950),
      cache_read: Math.round(aiMin * 24_000),
      cache_write: Math.round(aiMin * 1_600)
    };
    const cost =
      (tokens.input * 5 + tokens.output * 25 + tokens.cache_read * 0.5 + tokens.cache_write * 6.25) / 1e6;
    const shares = (mix: [string, number][]) =>
      Object.fromEntries(mix.map(([k, v]) => [k, Math.round((minutes * M * v) / 100)]));
    return {
      ...base,
      hand,
      ai,
      away: Math.round(ai * noise(seed + 4) * 0.3),
      prompts: tasks + Math.round(tasks * meta.reprompts),
      tasks,
      reprompts: Math.round(tasks * meta.reprompts),
      commits,
      languages: shares(traits.languages),
      tools: shares(traits.tools),
      last_ts: localDay(d.date) + (17 * 60 + Math.round(noise(seed + 5) * 90)) * 60_000,
      ai_lines_checked: checked,
      ai_lines_kept: Math.round((checked * meta.keptAi) / 100),
      rework_rounds: Math.round(tasks * meta.reprompts * 0.5),
      fix_loops: Math.round(tasks * meta.reprompts * 0.25),
      agent_lines: Math.round((lines * (100 - meta.handShare)) / 100),
      own_lines: Math.round((lines * meta.handShare) / 100),
      tokens,
      cost_usd: cost,
      checkins: ai ? Math.min(3, Math.round(noise(seed + 6) * 3)) : 0,
      dayCost: cost / Math.min(1, traits.weight * 1.4)
    };
  });

  // Today follows the Today page's sample; earlier days are made up from the numbers above.
  const log: LogDay[] = [];
  for (let i = n - 1; i >= Math.max(0, n - 30); i--) {
    const row = days[i];
    const entries: LogEntry[] = [];
    if (row.date === endIso) {
      for (const s of today.sessions.filter((x) => x.project === name))
        entries.push({
          kind: 'session',
          at: s.start,
          end: s.end,
          seconds: (clockToMin(s.end) - clockToMin(s.start)) * M,
          counted: s.counted,
          prompts: s.prompts
        });
      for (const m of today.markers) {
        const owner = today.sessions.find((s) => s.start <= m.at && s.end >= m.at)?.project;
        if (owner !== name) continue;
        if (m.kind === 'commit')
          entries.push({ kind: 'commit', at: m.at, commit: hex(clockToMin(m.at)), byAgent: true, added: 84, removed: 21 });
        else entries.push({ kind: 'checkin', at: m.at, text: byte.notes.find((x) => x.at === m.at)?.text ?? null });
      }
    } else if (row.hand + row.ai > 0) {
      const seed = i * 53 + pi * 389;
      const total = Math.round((row.hand + row.ai) / 60);
      let t = 9 * 60 + Math.round(noise(seed) * 5) * 30;
      let left = total;
      const parts = left > 150 ? 3 : left > 60 ? 2 : 1;
      for (let k = 0; k < parts && left > 0; k++) {
        const len = k === parts - 1 ? left : Math.round(left / (parts - k) + (noise(seed + k) - 0.5) * 20);
        entries.push({
          kind: 'session',
          at: clock(t),
          end: clock(t + len),
          seconds: len * M,
          counted: true,
          prompts: Math.round((row.prompts * len) / Math.max(1, total))
        });
        if (k < row.checkins)
          entries.push({ kind: 'checkin', at: clock(t + Math.round(len / 2)), text: sampleNotes[(seed + k) % sampleNotes.length] });
        if (k < row.commits)
          entries.push({
            kind: 'commit',
            at: clock(t + len - 4),
            commit: hex(seed + k),
            byAgent: noise(seed + k + 9) > meta.handShare / 100,
            added: Math.round(20 + noise(seed + k + 11) * 160),
            removed: Math.round(noise(seed + k + 12) * 60)
          });
        t += len;
        if (k === 0 && row.away >= 5 * M) {
          const away = Math.round(row.away / 60);
          entries.push({ kind: 'session', at: clock(t), end: clock(t + away), seconds: away * M, counted: false, prompts: 0 });
          t += away;
        }
        left -= len;
        t += 20 + Math.round(noise(seed + k + 20) * 60);
      }
    }
    for (const s of snapshots.filter((x) => x.project === name && x.date === row.date))
      entries.push({ kind: 'snapshot', at: s.at, branch: s.branch, commit: s.commit, files: s.filesChanged });
    if (entries.length === 0) continue;
    entries.sort((a, b) => a.at.localeCompare(b.at));
    log.push({ date: row.date, seconds: row.hand + row.ai, entries });
  }

  const lastTs = Math.max(0, ...days.map((d) => d.last_ts ?? 0)) || null;
  return { name, days, log, lastTs: name === 'hindsight' ? Date.now() - 12 * 60_000 : lastTs };
}

// ---- usage: tokens by model and agent ----------------------------------------------------------

/** Sample API prices per million tokens [input, output, cache read]; the real table is in
 *  crates/hindsight-core/src/pricing.rs. Cache writes cost 1.25x input. */
const samplePrices: Record<string, [number, number, number]> = {
  'claude-opus-5-5': [4, 20, 0.2],
  'claude-sonnet-5-5': [2, 10, 0.1],
  'claude-haiku-5-5': [0.1, 0.5, 0.01]
};

/** Sample days further back than this stand for rollups from before models were kept. */
const usageSplitDays = 150;

/** [agent, model, share of the day's tokens, how often it shows up (0..1)]. */
const usageMix: [string, string, number, number][] = [
  ['claude_code', 'claude-opus-5-5', 0.62, 1],
  ['claude_code', 'claude-sonnet-5-5', 0.14, 0.8],
  ['claude_code', 'claude-haiku-5-5', 0.04, 0.7],
  ['codex', 'gpt-5.5', 0.14, 0.45],
  ['cursor_agent', 'claude-sonnet-5-5', 0.07, 0.35],
  ['opencode', 'unknown', 0.03, 0.15]
];

function samplePrice(model: string, t: Tokens): Pick<UsageRow, 'cost_usd' | 'cache_saved_usd'> {
  const p = samplePrices[model];
  if (!p) return { cost_usd: null, cache_saved_usd: null };
  const [input, output, read] = p;
  return {
    cost_usd: (t.input * input + t.output * output + t.cache_read * read + t.cache_write * input * 1.25) / 1e6,
    cache_saved_usd: (t.cache_read * (input - read)) / 1e6
  };
}

/** One sample day of agent usage, split from what its sample projects used. `back` is how
 *  many days before today it is. */
export function usageDay(date: string, back: number, projects: { name: string; tokens: Tokens }[]): UsageDay {
  const sum: Tokens = { input: 0, output: 0, cache_read: 0, cache_write: 0 };
  for (const p of projects) for (const k of Object.keys(sum) as (keyof Tokens)[]) sum[k] += p.tokens[k];
  const total = sum.input + sum.output + sum.cache_read + sum.cache_write;
  const day: UsageDay = { date, tokens: sum, cost: 0, models: {}, agents: {}, projects: [] };
  if (total === 0) return day;

  if (back > usageSplitDays) {
    // An older rollup: totals and a price, nothing by model.
    day.cost = samplePrice('claude-opus-5-5', sum).cost_usd ?? 0;
  } else {
    const seed = back * 53 + 7;
    const picked = usageMix.filter((m, i) => i === 0 || noise(seed + i) < m[3]);
    const weight = picked.reduce((t, m) => t + m[2], 0);
    const tokens: Tokens = { input: 0, output: 0, cache_read: 0, cache_write: 0 };
    const add = (into: Record<string, UsageRow>, key: string, r: UsageRow) => {
      const o = (into[key] ??= { runs: 0, tokens: { input: 0, output: 0, cache_read: 0, cache_write: 0 }, cost_usd: null, cache_saved_usd: null });
      o.runs += r.runs;
      for (const k of Object.keys(tokens) as (keyof Tokens)[]) o.tokens[k] += r.tokens[k];
      if (r.cost_usd !== null) o.cost_usd = (o.cost_usd ?? 0) + r.cost_usd;
      if (r.cache_saved_usd != null) o.cache_saved_usd = (o.cache_saved_usd ?? 0) + r.cache_saved_usd;
    };
    for (const [agent, model, share] of picked) {
      const f = share / weight;
      const t: Tokens = {
        input: Math.round(sum.input * f),
        output: Math.round(sum.output * f),
        cache_read: Math.round(sum.cache_read * f),
        cache_write: Math.round(sum.cache_write * f)
      };
      const size = t.input + t.output + t.cache_read + t.cache_write;
      if (size === 0) continue;
      for (const k of Object.keys(tokens) as (keyof Tokens)[]) tokens[k] += t[k];
      const row: UsageRow = { runs: Math.max(1, Math.round(size / 450_000)), tokens: t, ...samplePrice(model, t) };
      add(day.models, model, row);
      add(day.agents, agent, row);
      day.cost += row.cost_usd ?? 0;
    }
    day.tokens = tokens;
  }

  // Each project's share of the day's price.
  day.projects = projects
    .map((p) => {
      const t = p.tokens.input + p.tokens.output + p.tokens.cache_read + p.tokens.cache_write;
      return { name: p.name, tokens: p.tokens, cost: (day.cost * t) / total };
    })
    .filter((p) => p.cost > 0);
  return day;
}
