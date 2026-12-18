//! One local day of one computer's events, rolled up for the dashboard: Hands-on,
//! Watching and Unattended time (per project too), where it went by language and tool, how
//! the agent was steered, what it cost, a timeline and the day's markers.
//!
//! The daemon rolls up its own computer's events; the server rolls up your other devices'
//! (`GET /api/v1/rollups`) and the daemon adds them in with [`DayRollup::merge`]. Effort
//! in a rollup is counted per device; the daemon replaces it with the server's official
//! numbers, which count all devices together.

use std::collections::{BTreeMap, HashMap, HashSet};

use crate::app;
use crate::attention::{self, AttentionConfig, CreditKind, CreditedInterval};
use crate::event::{
    CheckinKind, ANTIGRAVITY_AGENT, CODEX, COPILOT, CURSOR_AGENT, GEMINI_CLI, OPENCODE, ZED_AGENT,
};
use crate::pricing::Tokens;
use crate::{recap, Event, EventKind, Source};
use chrono::{DateTime, Duration, Utc};
use serde::{Deserialize, Serialize};

/// Bump when the rollup's shape or rules change, so cached days are recomputed.
pub const VERSION: i64 = 10;
/// Events from this long before a day go into [`compute`] too, so runs that started before
/// midnight are complete.
pub const LOOKBEHIND: Duration = Duration::hours(6);
/// Events from this long after a day go in too: run endings and Watching confirmations.
pub const LOOKAHEAD: Duration = Duration::hours(1);
/// Days this recent can still change (editor heartbeats can arrive days late), so they are
/// recomputed rather than read from a cache.
pub const RECOMPUTE_DAYS: i64 = 8;

/// The [`DayRollup::models`] key for runs that didn't say which model they used.
pub const UNKNOWN_MODEL: &str = "unknown";

/// Timeline spans closer than this merge into one block, so a day reads as a few sessions
/// rather than a hundred slivers.
const BLOCK_GAP_MS: i64 = 10 * 60 * 1000;
/// Unattended stretches shorter than this are left off the timeline (they still count in
/// the Unattended total).
const MIN_AWAY_BLOCK_MS: i64 = 2 * 60 * 1000;
/// How far back a minute of effort looks for the language being worked on.
const LANGUAGE_LOOKBACK_MS: i64 = 15 * 60 * 1000;
/// How far from a minute of Hands-on in a terminal to look for the agent running there.
const AGENT_NEARBY_MS: i64 = 15 * 60 * 1000;

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct ProjectDay {
    pub project: Option<String>,
    pub hand: u64,
    pub ai: u64,
    pub away: u64,
    pub prompts: u64,
    /// Agent sessions you prompted in.
    pub tasks: u64,
    /// Prompts after the first in each session.
    pub reprompts: u64,
    pub commits: u64,
    /// Seconds of effort per language and per tool.
    pub languages: BTreeMap<String, u64>,
    pub tools: BTreeMap<String, u64>,
    /// Unix ms of the last event for this project.
    pub last_ts: Option<i64>,
    /// Agent-written lines from this day checked a week later, and how many were still there.
    #[serde(default)]
    pub ai_lines_checked: u64,
    #[serde(default)]
    pub ai_lines_kept: u64,
    /// Prompts that sent the agent back to change a file it had already changed that day.
    #[serde(default)]
    pub rework_rounds: u64,
    /// Failed tool calls you steered the agent through (see [`fix_loops`]).
    #[serde(default)]
    pub fix_loops: u64,
    /// Lines this day's commits added to code files: not typed by you (the agent's, pasted
    /// or generated), and typed by you. Only commits that say what you typed count.
    #[serde(default)]
    pub agent_lines: u64,
    #[serde(default)]
    pub own_lines: u64,
    /// Tokens the agent used on this project, and what they'd cost at API prices.
    #[serde(default)]
    pub tokens: Tokens,
    #[serde(default)]
    pub cost_usd: f64,
}

/// Finished agent runs of one model or one agent: how many, their tokens, and what those
/// would cost at API prices.
#[derive(Debug, Clone, Copy, Default, PartialEq, Serialize, Deserialize)]
pub struct UsageRow {
    pub runs: u32,
    pub tokens: Tokens,
    /// `None` when no run here used a model with a known price, so an unknown price never
    /// reads as $0. An agent that used known and unknown models carries the known part.
    pub cost_usd: Option<f64>,
    /// What the cache reads saved against paying the input price for them (`None` like
    /// `cost_usd`).
    #[serde(default)]
    pub cache_saved_usd: Option<f64>,
}

impl UsageRow {
    fn add(&mut self, o: &UsageRow) {
        let sum = |a: Option<f64>, b: Option<f64>| match (a, b) {
            (Some(a), Some(b)) => Some(a + b),
            (a, b) => a.or(b),
        };
        self.runs += o.runs;
        self.tokens.add(&o.tokens);
        self.cost_usd = sum(self.cost_usd, o.cost_usd);
        self.cache_saved_usd = sum(self.cache_saved_usd, o.cache_saved_usd);
    }
}

/// A stretch of the timeline. Counted blocks are effort; the rest is an agent running
/// with nobody there.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Block {
    pub start: i64,
    pub end: i64,
    pub counted: bool,
    pub project: Option<String>,
    pub prompts: u64,
    /// Seconds that actually count inside the block (it may span short gaps), or the
    /// block's length for unattended blocks.
    pub seconds: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum MarkerKind {
    Checkin,
    Note,
    Snapshot,
    Commit,
}

/// Something that happened at a moment: a check-in, note, snapshot or commit.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Marker {
    pub ts: i64,
    pub kind: MarkerKind,
    pub project: Option<String>,
    /// What you wrote, for check-ins and notes.
    #[serde(skip_serializing_if = "Option::is_none")]
    pub text: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub branch: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub commit: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_added: Option<u32>,
    #[serde(skip_serializing_if = "Option::is_none")]
    pub lines_removed: Option<u32>,
    /// Commits only: made by the agent from inside Claude Code.
    #[serde(default, skip_serializing_if = "std::ops::Not::not")]
    pub by_agent: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Serialize, Deserialize)]
pub struct DayRollup {
    /// Local calendar day, `YYYY-MM-DD`.
    pub date: String,
    pub hand: u64,
    pub ai: u64,
    pub away: u64,
    pub checkins: u64,
    pub projects: Vec<ProjectDay>,
    pub languages: BTreeMap<String, u64>,
    pub tools: BTreeMap<String, u64>,
    pub prompts: u64,
    pub tasks: u64,
    pub reprompts: u64,
    pub diffs_reviewed: u64,
    pub commits: u64,
    /// Union of agent run time, attended or not.
    pub agent_seconds: u64,
    /// Lines the agent's edits added.
    pub ai_lines_added: u64,
    pub tokens: Tokens,
    /// What `tokens` would cost at API prices (models we don't know add nothing).
    pub cost_usd: f64,
    /// Finished agent runs by model id ([`UNKNOWN_MODEL`] when the run didn't say). Empty
    /// in rollups from before it was kept; only runs that reported tokens count.
    #[serde(default)]
    pub models: BTreeMap<String, UsageRow>,
    /// The same by agent: the run's source (`claude_code`, `codex`, `cursor_agent`, ...).
    #[serde(default)]
    pub agents: BTreeMap<String, UsageRow>,
    pub blocks: Vec<Block>,
    pub markers: Vec<Marker>,
    /// First and last sign of you at the computer (unix ms).
    pub first_ts: Option<i64>,
    pub last_ts: Option<i64>,
    /// Agent-written lines from this day checked a week later, and how many were kept.
    #[serde(default)]
    pub ai_lines_checked: u64,
    #[serde(default)]
    pub ai_lines_kept: u64,
    /// Prompts that sent the agent back to change a file it had already changed that day:
    /// iteration you drove, as opposed to a one-shot.
    #[serde(default)]
    pub rework_rounds: u64,
    /// Failed tool calls you steered the agent through: a command failed, you wrote it a
    /// real prompt, and the same tool then worked. Shown, never credited.
    #[serde(default)]
    pub fix_loops: u64,
    /// Lines this day's commits added to code files: not typed by you (the agent's, pasted
    /// or generated), and typed by you in an editor with the Hindsight extension. Commits
    /// from before typed lines were tracked say nothing about either and are left out.
    #[serde(default)]
    pub agent_lines: u64,
    #[serde(default)]
    pub own_lines: u64,
    /// Effort numbers are the server's official ones (all devices).
    #[serde(default)]
    pub official: bool,
    /// A short summary your own Claude wrote of the finished day.
    #[serde(default)]
    pub summary: Option<String>,
}

impl DayRollup {
    pub fn effort(&self) -> u64 {
        self.hand + self.ai
    }

    pub fn project_mut(&mut self, project: &Option<String>) -> &mut ProjectDay {
        if let Some(i) = self.projects.iter().position(|p| &p.project == project) {
            return &mut self.projects[i];
        }
        self.projects.push(ProjectDay {
            project: project.clone(),
            ..ProjectDay::default()
        });
        self.projects.last_mut().expect("just pushed")
    }

    /// Nothing happened on this day.
    pub fn is_empty(&self) -> bool {
        *self
            == DayRollup {
                date: self.date.clone(),
                ..DayRollup::default()
            }
    }

    /// Add another device's rollup of the same day: counts add up, the timeline and markers
    /// interleave. Effort adds up too, so it overcounts where the devices overlapped until
    /// the server's official numbers replace it.
    pub fn merge(&mut self, o: &DayRollup) {
        self.hand += o.hand;
        self.ai += o.ai;
        self.away += o.away;
        self.checkins += o.checkins;
        for op in &o.projects {
            self.project_mut(&op.project).merge(op);
        }
        add_maps(&mut self.languages, &o.languages);
        add_maps(&mut self.tools, &o.tools);
        self.prompts += o.prompts;
        self.tasks += o.tasks;
        self.reprompts += o.reprompts;
        self.diffs_reviewed += o.diffs_reviewed;
        self.commits += o.commits;
        self.agent_seconds += o.agent_seconds;
        self.ai_lines_added += o.ai_lines_added;
        self.tokens.add(&o.tokens);
        self.cost_usd += o.cost_usd;
        add_usage(&mut self.models, &o.models);
        add_usage(&mut self.agents, &o.agents);
        self.blocks.extend(o.blocks.iter().cloned());
        self.blocks.sort_by_key(|b| b.start);
        self.markers.extend(o.markers.iter().cloned());
        self.markers.sort_by_key(|m| m.ts);
        self.first_ts = min_some(self.first_ts, o.first_ts);
        self.last_ts = self.last_ts.max(o.last_ts);
        self.ai_lines_checked += o.ai_lines_checked;
        self.ai_lines_kept += o.ai_lines_kept;
        self.rework_rounds += o.rework_rounds;
        self.fix_loops += o.fix_loops;
        self.agent_lines += o.agent_lines;
        self.own_lines += o.own_lines;
        if self.summary.is_none() {
            self.summary.clone_from(&o.summary);
        }
        self.projects
            .sort_by_key(|p| std::cmp::Reverse((p.hand + p.ai, p.last_ts)));
    }
}

impl ProjectDay {
    fn merge(&mut self, o: &ProjectDay) {
        self.hand += o.hand;
        self.ai += o.ai;
        self.away += o.away;
        self.prompts += o.prompts;
        self.tasks += o.tasks;
        self.reprompts += o.reprompts;
        self.commits += o.commits;
        add_maps(&mut self.languages, &o.languages);
        add_maps(&mut self.tools, &o.tools);
        self.last_ts = self.last_ts.max(o.last_ts);
        self.ai_lines_checked += o.ai_lines_checked;
        self.ai_lines_kept += o.ai_lines_kept;
        self.rework_rounds += o.rework_rounds;
        self.fix_loops += o.fix_loops;
        self.agent_lines += o.agent_lines;
        self.own_lines += o.own_lines;
        self.tokens.add(&o.tokens);
        self.cost_usd += o.cost_usd;
    }
}

fn add_maps(into: &mut BTreeMap<String, u64>, from: &BTreeMap<String, u64>) {
    for (k, v) in from {
        *into.entry(k.clone()).or_default() += v;
    }
}

fn add_usage(into: &mut BTreeMap<String, UsageRow>, from: &BTreeMap<String, UsageRow>) {
    for (k, v) in from {
        into.entry(k.clone()).or_default().add(v);
    }
}

/// The [`DayRollup::agents`] key for a source: its serde name, in snake case for the agents
/// that travel as [`Source::Other`] too.
fn agent_key(source: &Source) -> String {
    match source {
        Source::ClaudeCode => "claude_code".into(),
        Source::Editor => "editor".into(),
        Source::Desktop => "desktop".into(),
        Source::Daemon => "daemon".into(),
        Source::Browser => "browser".into(),
        Source::Git => "git".into(),
        Source::Other(name) => name.replace('-', "_"),
    }
}

fn min_some(a: Option<i64>, b: Option<i64>) -> Option<i64> {
    match (a, b) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// What a source is called on the dashboard, when its events don't name an app.
fn tool_label(source: &Source) -> String {
    match source {
        Source::ClaudeCode => "Claude Code".into(),
        // An editor plugin that didn't say which editor (WakaTime, older extensions).
        Source::Editor => "Editor".into(),
        Source::Browser => "Browser".into(),
        Source::Desktop => "Byte".into(),
        // Presence from before it recorded the app: a terminal or an editor.
        Source::Daemon => "Terminal or editor".into(),
        Source::Git => "Git".into(),
        Source::Other(name) if name == OPENCODE => "OpenCode".into(),
        Source::Other(name) if name == ZED_AGENT => "Zed agent".into(),
        Source::Other(name) if name == CODEX => "Codex".into(),
        Source::Other(name) if name == CURSOR_AGENT => "Cursor agent".into(),
        Source::Other(name) if name == ANTIGRAVITY_AGENT => "Antigravity agent".into(),
        Source::Other(name) if name == GEMINI_CLI => "Gemini CLI".into(),
        Source::Other(name) if name == COPILOT => "Copilot".into(),
        Source::Other(name) => name.clone(),
    }
}

fn ms(t: DateTime<Utc>) -> i64 {
    t.timestamp_millis()
}

/// Sorted, merged union of spans.
fn union(mut spans: Vec<(i64, i64)>) -> Vec<(i64, i64)> {
    spans.retain(|(s, e)| e > s);
    spans.sort();
    let mut out: Vec<(i64, i64)> = Vec::new();
    for (s, e) in spans {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

/// Agent run spans: per session, from a run's start to its finish, or to its last activity
/// when it went quiet for longer than the run timeout.
fn agent_runs(events: &[&Event]) -> Vec<(i64, i64)> {
    let timeout = attention::RUN_IDLE_TIMEOUT_SECS * 1000;
    let mut open: HashMap<Option<&str>, (i64, i64)> = HashMap::new();
    let mut spans = Vec::new();
    for e in events.iter().filter(|e| e.kind.is_agent_signal()) {
        let t = ms(e.ts);
        let key = e.meta.session_hash.as_deref();
        if let Some(&(s, last)) = open.get(&key) {
            if t - last > timeout {
                spans.push((s, last));
                open.remove(&key);
            }
        }
        match e.kind {
            EventKind::AgentRunStarted => {
                open.entry(key).or_insert((t, t));
            }
            EventKind::ToolUsed => {
                open.entry(key).or_insert((t, t)).1 = t;
            }
            EventKind::AgentRunFinished => {
                if let Some((s, _)) = open.remove(&key) {
                    spans.push((s, t));
                }
            }
            _ => {}
        }
    }
    spans.extend(open.into_values());
    union(spans)
}

/// Seconds of `iv` inside `[lo, hi)`, attributed per minute to a language and a tool.
fn attribute(
    iv: &CreditedInterval,
    (lo, hi): (i64, i64),
    sorted: &[&Event],
    times: &[i64],
    languages: &mut BTreeMap<String, u64>,
    tools: &mut BTreeMap<String, u64>,
) {
    let (s, e) = (ms(iv.start).max(lo), ms(iv.end).min(hi));
    let mut t = s;
    while t < e {
        let slice_end = (t + 60_000).min(e);
        let secs = ((slice_end - t) / 1000).max(0) as u64;
        let mid = t + (slice_end - t) / 2;
        let idx = times.partition_point(|&u| u <= mid + 30_000);
        let before = || sorted[..idx].iter().rev();

        let language = before()
            .take_while(|ev| ms(ev.ts) >= mid - LANGUAGE_LOOKBACK_MS)
            .find(|ev| ev.project == iv.project && ev.meta.language.is_some())
            .and_then(|ev| ev.meta.language.clone());
        if let Some(l) = language {
            *languages.entry(l).or_default() += secs;
        }

        let tool = match iv.kind {
            // The agent that was working: the nearest agent signal before this minute, else
            // the first after it (a run whose first event lands just past the minute). With
            // several agents, guessing one by name would be wrong.
            CreditKind::Watching => before()
                .find(|ev| ev.kind.is_agent_signal())
                .or_else(|| sorted[idx..].iter().find(|ev| ev.kind.is_agent_signal()))
                .map_or_else(|| "Agents".to_string(), |ev| tool_label(&ev.source)),
            // The app you were in, from the newest sign of you. In a terminal (or where the
            // app wasn't recorded) that's the agent you were working with there, if any.
            CreditKind::HandsOn => {
                let agent = || {
                    before()
                        .take_while(|ev| ms(ev.ts) >= mid - AGENT_NEARBY_MS)
                        .find(|ev| ev.source.is_agent())
                        .or_else(|| {
                            sorted[idx..]
                                .iter()
                                .take_while(|ev| ms(ev.ts) <= mid + AGENT_NEARBY_MS)
                                .find(|ev| ev.source.is_agent())
                        })
                        .map(|ev| tool_label(&ev.source))
                };
                match before().find(|ev| ev.is_human_signal()) {
                    Some(ev) if ev.source.is_agent() => tool_label(&ev.source),
                    Some(ev) => match ev.meta.app.as_deref() {
                        Some(app::TERMINAL) => agent().unwrap_or_else(|| app::TERMINAL.into()),
                        Some(app) => app.to_string(),
                        None => agent().unwrap_or_else(|| tool_label(&ev.source)),
                    },
                    None => agent().unwrap_or_else(|| "Other".into()),
                }
            }
        };
        *tools.entry(tool).or_default() += secs;
        t = slice_end;
    }
}

/// Prompts, agent sessions prompted in, and reprompts (prompts after a session's first).
fn steering<'a>(prompts: impl Iterator<Item = &'a Event>) -> (u64, u64, u64) {
    let mut per_session: HashMap<(Option<&str>, Option<&str>), u64> = HashMap::new();
    for e in prompts {
        *per_session
            .entry((e.meta.session_hash.as_deref(), e.project.as_deref()))
            .or_default() += 1;
    }
    let prompts: u64 = per_session.values().sum();
    let tasks = per_session.len() as u64;
    (prompts, tasks, prompts - tasks)
}

/// Rework rounds per project. A round is one prompt and the edits the agent makes in that
/// session until the next one. It is rework when it changes a file that an earlier round
/// that day (any session, same project) already changed: you looked at the result and sent
/// it back. Edits the agent makes on its own within a round, however many, don't add rounds.
fn rework_rounds<'a>(events: impl Iterator<Item = &'a Event>) -> HashMap<Option<String>, u64> {
    struct Round<'a> {
        project: Option<&'a str>,
        files: HashSet<&'a str>,
        rework: bool,
    }
    // Files changed by finished rounds (or before the day's first prompt), per project.
    let mut done: HashMap<Option<&str>, HashSet<&str>> = HashMap::new();
    let mut open: HashMap<Option<&str>, Round> = HashMap::new();
    let mut out: HashMap<Option<String>, u64> = HashMap::new();
    for e in events {
        let session = e.meta.session_hash.as_deref();
        match e.kind {
            EventKind::PromptSubmitted => {
                if let Some(r) = open.remove(&session) {
                    done.entry(r.project).or_default().extend(r.files);
                }
                let round = Round {
                    project: e.project.as_deref(),
                    files: HashSet::new(),
                    rework: false,
                };
                open.insert(session, round);
            }
            EventKind::ToolUsed => {
                let changed = e.meta.lines_added.unwrap_or(0) + e.meta.lines_removed.unwrap_or(0);
                let Some(file) = e.meta.entity_hash.as_deref().filter(|_| changed > 0) else {
                    continue;
                };
                let project = e.project.as_deref();
                let Some(round) = open.get_mut(&session) else {
                    done.entry(project).or_default().insert(file);
                    continue;
                };
                let earlier = done.get(&project).is_some_and(|f| f.contains(file));
                if earlier && !round.rework {
                    round.rework = true;
                    *out.entry(round.project.map(String::from)).or_default() += 1;
                }
                round.files.insert(file);
            }
            _ => {}
        }
    }
    out
}

/// Fix loops per project: Jadud's Error Quotient, adapted to agents. A tool call fails in
/// a session, you write a real prompt in that session (not a quick "try again", see
/// [`attention::is_quick_reply`]), and later the same tool works there: a failure you
/// steered through. A failure the agent gets past on its own before you write anything
/// doesn't count, and several failures of one tool before the fix make one loop. Counted
/// on the day of the success, for its project.
fn fix_loops<'a>(events: impl Iterator<Item = &'a Event>) -> HashMap<Option<String>, u64> {
    #[derive(PartialEq)]
    enum Stage {
        Failed,
        Steered,
    }
    let mut open: HashMap<(Option<&str>, &str), Stage> = HashMap::new();
    let mut out: HashMap<Option<String>, u64> = HashMap::new();
    for e in events {
        let session = e.meta.session_hash.as_deref();
        match e.kind {
            EventKind::ToolUsed => {
                let Some(tool) = e.meta.tool_name.as_deref() else {
                    continue;
                };
                if e.meta.tool_failed == Some(true) {
                    open.entry((session, tool)).or_insert(Stage::Failed);
                } else if open.remove(&(session, tool)) == Some(Stage::Steered) {
                    *out.entry(e.project.clone()).or_default() += 1;
                }
            }
            EventKind::PromptSubmitted if !attention::is_quick_reply(e) => {
                for ((s, _), stage) in &mut open {
                    if *s == session {
                        *stage = Stage::Steered;
                    }
                }
            }
            _ => {}
        }
    }
    out
}

fn marker(e: &Event) -> Option<Marker> {
    let kind = match (e.kind, e.meta.checkin_kind) {
        (EventKind::CheckinAnswered, Some(CheckinKind::Note)) => MarkerKind::Note,
        (EventKind::CheckinAnswered, Some(CheckinKind::Snapshot)) => MarkerKind::Snapshot,
        (EventKind::CheckinAnswered, _) => MarkerKind::Checkin,
        (EventKind::Commit, _) => MarkerKind::Commit,
        _ => return None,
    };
    Some(Marker {
        ts: ms(e.ts),
        kind,
        project: e.project.clone(),
        text: e.meta.checkin_text.clone(),
        branch: e.meta.git_branch.clone(),
        commit: e.meta.commit_hash.clone(),
        files_changed: e.meta.files_changed,
        lines_added: (kind == MarkerKind::Commit)
            .then_some(e.meta.lines_added)
            .flatten(),
        lines_removed: (kind == MarkerKind::Commit)
            .then_some(e.meta.lines_removed)
            .flatten(),
        by_agent: kind == MarkerKind::Commit && e.source.is_agent(),
    })
}

/// Roll up `[start, end)` (clipped to `now`). Pass events from a few hours before `start`
/// and an hour after `end` too, so runs crossing midnight are complete.
pub fn compute(
    events: &[Event],
    cfg: &AttentionConfig,
    start: DateTime<Utc>,
    end: DateTime<Utc>,
    now: DateTime<Utc>,
    date: &str,
) -> DayRollup {
    let stop = end.min(now);
    let mut day = DayRollup {
        date: date.to_string(),
        ..DayRollup::default()
    };
    if stop <= start {
        return day;
    }
    let (lo, hi) = (ms(start), ms(stop));

    // Effort, the same way the recap counts it.
    let r = recap::compute(events, cfg, start, stop, date);
    day.hand = r.human_seconds;
    day.ai = r.ai_assisted_seconds;
    day.away = r.unattended_seconds;
    day.checkins = r.checkins;
    for p in &r.projects {
        let pd = day.project_mut(&p.project);
        pd.hand = p.human_seconds;
        pd.ai = p.ai_assisted_seconds;
        pd.away = p.unattended_seconds;
    }

    let mut sorted: Vec<&Event> = events.iter().collect();
    sorted.sort_by_key(|e| e.ts);
    let times: Vec<i64> = sorted.iter().map(|e| ms(e.ts)).collect();
    let inside = |e: &&Event| (lo..hi).contains(&ms(e.ts));
    let today: Vec<&Event> = sorted.iter().copied().filter(inside).collect();

    // Languages and tools, per project and overall.
    let (credited, unattended) = attention::breakdown(events, cfg, stop);
    for iv in &credited {
        let mut langs = BTreeMap::new();
        let mut tools = BTreeMap::new();
        attribute(iv, (lo, hi), &sorted, &times, &mut langs, &mut tools);
        let pd = day.project_mut(&iv.project);
        for (k, v) in &langs {
            *pd.languages.entry(k.clone()).or_default() += v;
        }
        for (k, v) in &tools {
            *pd.tools.entry(k.clone()).or_default() += v;
        }
        for (k, v) in langs {
            *day.languages.entry(k).or_default() += v;
        }
        for (k, v) in tools {
            *day.tools.entry(k).or_default() += v;
        }
    }

    // Steering.
    let is_prompt = |e: &&&Event| e.kind == EventKind::PromptSubmitted;
    (day.prompts, day.tasks, day.reprompts) = steering(today.iter().filter(is_prompt).copied());
    let mut by_project: BTreeMap<Option<String>, Vec<&Event>> = BTreeMap::new();
    for e in today.iter().filter(is_prompt) {
        by_project.entry(e.project.clone()).or_default().push(e);
    }
    for (project, prompts) in by_project {
        let (p, t, rp) = steering(prompts.into_iter());
        let pd = day.project_mut(&project);
        (pd.prompts, pd.tasks, pd.reprompts) = (p, t, rp);
    }

    // Rework: iteration you drove.
    for (project, n) in rework_rounds(today.iter().copied()) {
        day.rework_rounds += n;
        day.project_mut(&project).rework_rounds = n;
    }

    // Failures you steered through. Like rework, shown and never credited.
    for (project, n) in fix_loops(today.iter().copied()) {
        day.fix_loops += n;
        day.project_mut(&project).fix_loops = n;
    }

    // Counts, tokens, markers.
    // Tokens per model, per project, so each project is priced model by model too., so each project is priced model by model too.
    let mut project_models: HashMap<Option<String>, BTreeMap<String, Tokens>> = HashMap::new();
    for e in &today {
        match e.kind {
            EventKind::DiffReviewed => day.diffs_reviewed += 1,
            EventKind::Commit => {
                // Only commits that say what you typed. Older ones counted everything the
                // agent's editing tools didn't write as yours (`own_lines`): unknown now.
                let (agent, own) = match e.meta.typed_lines {
                    Some(typed) => (u64::from(e.meta.agent_lines.unwrap_or(0)), u64::from(typed)),
                    None => (0, 0),
                };
                day.commits += 1;
                day.agent_lines += agent;
                day.own_lines += own;
                let pd = day.project_mut(&e.project);
                pd.commits += 1;
                pd.agent_lines += agent;
                pd.own_lines += own;
            }
            EventKind::ToolUsed => day.ai_lines_added += u64::from(e.meta.lines_added.unwrap_or(0)),
            EventKind::AgentRunFinished => {
                let t = Tokens {
                    input: e.meta.input_tokens.unwrap_or(0),
                    output: e.meta.output_tokens.unwrap_or(0),
                    cache_read: e.meta.cache_read_tokens.unwrap_or(0),
                    cache_write: e.meta.cache_write_tokens.unwrap_or(0),
                };
                if t.total() > 0 {
                    let model = e
                        .meta
                        .model
                        .as_deref()
                        .map(str::trim)
                        .filter(|m| !m.is_empty())
                        .unwrap_or(UNKNOWN_MODEL)
                        .to_string();
                    let run = UsageRow {
                        runs: 1,
                        tokens: t,
                        cost_usd: t.cost_usd(&model),
                        cache_saved_usd: t.cache_savings_usd(&model),
                    };
                    day.tokens.add(&t);
                    day.project_mut(&e.project).tokens.add(&t);
                    day.models.entry(model.clone()).or_default().add(&run);
                    day.agents
                        .entry(agent_key(&e.source))
                        .or_default()
                        .add(&run);
                    project_models
                        .entry(e.project.clone())
                        .or_default()
                        .entry(model)
                        .or_default()
                        .add(&t);
                }
            }
            _ => {}
        }
        if let Some(m) = marker(e) {
            day.markers.push(m);
        }
        if e.project.is_some() && !matches!(e.kind, EventKind::UserActive | EventKind::FocusLost) {
            let t = ms(e.ts);
            let pd = day.project_mut(&e.project);
            pd.last_ts = Some(pd.last_ts.map_or(t, |l| l.max(t)));
        }
        if e.is_human_signal() {
            let t = ms(e.ts);
            day.first_ts.get_or_insert(t);
            day.last_ts = Some(t);
        }
    }
    // `fold` rather than `sum`: an empty float sum is -0.0.
    let price = |models: &BTreeMap<String, Tokens>| {
        models
            .iter()
            .filter_map(|(m, t)| t.cost_usd(m))
            .fold(0.0, |a, b| a + b)
    };
    day.cost_usd = day
        .models
        .values()
        .filter_map(|m| m.cost_usd)
        .fold(0.0, |a, b| a + b);
    for (project, models) in &project_models {
        day.project_mut(project).cost_usd = price(models);
    }

    // Agent run time.
    let runs = agent_runs(&sorted);
    day.agent_seconds = runs
        .iter()
        .map(|&(s, e)| ((e.min(hi) - s.max(lo)).max(0) / 1000) as u64)
        .sum();

    // Timeline.
    let prompts_in = |s: i64, e: i64| {
        today
            .iter()
            .filter(|ev| ev.kind == EventKind::PromptSubmitted && (s..=e).contains(&ms(ev.ts)))
            .count() as u64
    };
    let mut counted: Vec<(i64, i64, Option<String>)> = credited
        .iter()
        .map(|iv| (ms(iv.start).max(lo), ms(iv.end).min(hi), iv.project.clone()))
        .filter(|(s, e, _)| e > s)
        .collect();
    counted.sort_by_key(|c| c.0);
    let mut groups: Vec<(i64, i64, HashMap<Option<String>, i64>)> = Vec::new();
    for (s, e, p) in counted {
        match groups.last_mut() {
            Some(g) if s - g.1 <= BLOCK_GAP_MS => {
                g.1 = g.1.max(e);
                *g.2.entry(p).or_default() += e - s;
            }
            _ => groups.push((s, e, HashMap::from([(p, e - s)]))),
        }
    }
    let counted_spans: Vec<(i64, i64)> = groups.iter().map(|g| (g.0, g.1)).collect();
    for (s, e, mix) in groups {
        let seconds = (mix.values().sum::<i64>() / 1000).max(0) as u64;
        let project = mix
            .into_iter()
            .max_by_key(|(p, secs)| (*secs, p.is_some()))
            .and_then(|(p, _)| p);
        day.blocks.push(Block {
            start: s,
            end: e,
            counted: true,
            project,
            prompts: prompts_in(s, e),
            seconds,
        });
    }
    // Unattended blocks fill what the counted blocks don't cover, merged across short gaps
    // (never across a counted block), and slivers are dropped.
    let away_raw = union(
        unattended
            .iter()
            .map(|u| (ms(u.start).max(lo), ms(u.end).min(hi)))
            .collect(),
    );
    let mut away_pieces: Vec<(i64, i64)> = Vec::new();
    for (s, e) in away_raw {
        let mut pieces = vec![(s, e)];
        for &(cs, ce) in &counted_spans {
            pieces = pieces
                .into_iter()
                .flat_map(|(a, b)| [(a, b.min(cs)), (a.max(ce), b)])
                .filter(|(a, b)| b > a)
                .collect();
        }
        away_pieces.extend(pieces);
    }
    away_pieces.sort();
    let mut away_spans: Vec<(i64, i64)> = Vec::new();
    for (s, e) in away_pieces {
        match away_spans.last_mut() {
            Some(last)
                if s - last.1 <= BLOCK_GAP_MS
                    && !counted_spans.iter().any(|&(cs, ce)| cs < s && ce > last.1) =>
            {
                last.1 = last.1.max(e);
            }
            _ => away_spans.push((s, e)),
        }
    }
    away_spans.retain(|(s, e)| e - s >= MIN_AWAY_BLOCK_MS);
    for (s, e) in away_spans {
        let project = unattended
            .iter()
            .find(|u| ms(u.start) < e && ms(u.end) > s)
            .and_then(|u| u.project.clone());
        day.blocks.push(Block {
            start: s,
            end: e,
            counted: false,
            project,
            prompts: 0,
            seconds: ((e - s) / 1000).max(0) as u64,
        });
    }
    day.blocks.sort_by_key(|b| b.start);

    day.projects
        .retain(|p| p.hand + p.ai + p.away + p.prompts + p.commits > 0 || p.last_ts.is_some());
    day.projects
        .sort_by_key(|p| std::cmp::Reverse((p.hand + p.ai, p.last_ts)));
    day
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::EventMeta;
    use chrono::TimeZone;

    fn cfg() -> AttentionConfig {
        AttentionConfig::with_seconds(300)
            .without_confirmation()
            .without_contribution()
            .without_prompt_input()
    }
    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }
    fn ev(kind: EventKind, secs: i64, project: &str, session: &str) -> Event {
        let mut e =
            Event::new(ts(secs), Source::ClaudeCode, kind).with_project(Some(project.into()));
        e.meta.session_hash = Some(session.into());
        e
    }

    fn day(events: &[Event]) -> DayRollup {
        compute(events, &cfg(), ts(0), ts(86_400), ts(86_400), "d")
    }

    #[test]
    fn effort_steering_and_runs() {
        let mut edit = ev(EventKind::ToolUsed, 1100, "a", "s1");
        edit.meta = EventMeta {
            language: Some("Rust".into()),
            lines_added: Some(12),
            session_hash: Some("s1".into()),
            tool_name: Some("Edit".into()),
            ..EventMeta::default()
        };
        let events = [
            ev(EventKind::PromptSubmitted, 1000, "a", "s1"),
            ev(EventKind::AgentRunStarted, 1000, "a", "s1"),
            edit,
            ev(EventKind::AgentRunFinished, 1200, "a", "s1"),
            ev(EventKind::PromptSubmitted, 1250, "a", "s1"),
            ev(EventKind::PromptSubmitted, 1260, "b", "s2"),
        ];
        let d = day(&events);
        assert_eq!((d.prompts, d.tasks, d.reprompts), (3, 2, 1));
        assert_eq!(d.ai_lines_added, 12);
        assert_eq!(d.agent_seconds, 200);
        assert!(d.effort() > 0);
        assert!(d.languages.get("Rust").copied().unwrap_or(0) > 0);
        assert!(d.tools.contains_key("Claude Code"));
        let a = d
            .projects
            .iter()
            .find(|p| p.project.as_deref() == Some("a"))
            .unwrap();
        assert_eq!((a.prompts, a.tasks, a.reprompts), (2, 1, 1));
        assert!(d.blocks.iter().any(|b| b.counted && b.prompts >= 1));
    }

    fn edit(secs: i64, session: &str, file: &str) -> Event {
        let mut e = ev(EventKind::ToolUsed, secs, "a", session);
        e.meta.entity_hash = Some(file.into());
        e.meta.lines_added = Some(3);
        e
    }

    #[test]
    fn rework_rounds_count_prompts_that_send_files_back() {
        let events = [
            // Round 1 writes f1 and f2, and the agent revises f1 on its own: no rework.
            ev(EventKind::PromptSubmitted, 100, "a", "s1"),
            edit(110, "s1", "f1"),
            edit(120, "s1", "f2"),
            edit(130, "s1", "f1"),
            // Round 2 changes f1 again (twice): one rework round.
            ev(EventKind::PromptSubmitted, 200, "a", "s1"),
            edit(210, "s1", "f1"),
            edit(220, "s1", "f1"),
            // Round 3 only touches a new file: not rework.
            ev(EventKind::PromptSubmitted, 300, "a", "s1"),
            edit(310, "s1", "f3"),
            // Another session sends f2 back: rework too.
            ev(EventKind::PromptSubmitted, 400, "a", "s2"),
            edit(410, "s2", "f2"),
            // Reading a file is no change.
            ev(EventKind::PromptSubmitted, 500, "a", "s1"),
            {
                let mut read = edit(510, "s1", "f3");
                read.meta.lines_added = None;
                read
            },
        ];
        let d = day(&events);
        assert_eq!(d.rework_rounds, 2);
        assert_eq!(d.projects[0].rework_rounds, 2);
    }

    #[test]
    fn fix_loops_count_failures_you_steered_through() {
        let tool = |secs, session: &str, name: &str, failed: bool| {
            let mut e = ev(EventKind::ToolUsed, secs, "a", session);
            e.meta.tool_name = Some(name.into());
            e.meta.tool_failed = failed.then_some(true);
            e
        };
        let prompt = |secs, session: &str, len: u32| {
            let mut e = ev(EventKind::PromptSubmitted, secs, "a", session);
            e.meta.text_len = Some(len);
            e
        };
        let events = [
            // Bash fails twice, you explain what's wrong, and it works: one loop.
            tool(100, "s1", "Bash", true),
            tool(110, "s1", "Bash", true),
            prompt(120, "s1", 60),
            tool(130, "s1", "Bash", false),
            // The agent gets past a failure on its own: no loop.
            tool(200, "s1", "Bash", true),
            tool(210, "s1", "Bash", false),
            // "try again" isn't steering, so the success after it isn't a loop either.
            tool(300, "s1", "Edit", true),
            prompt(310, "s1", 9),
            tool(320, "s1", "Edit", false),
            // A prompt in another session steers nothing here, and a success of another
            // tool doesn't close the loop.
            tool(400, "s1", "Bash", true),
            prompt(410, "s2", 60),
            tool(420, "s1", "Bash", false),
            tool(500, "s1", "Edit", true),
            prompt(510, "s1", 60),
            tool(520, "s1", "Read", false),
            tool(530, "s1", "Edit", false),
        ];
        let d = day(&events);
        assert_eq!(d.fix_loops, 2);
        assert_eq!(d.projects[0].fix_loops, 2);
        // Shown, never credited: the same day with every call a success earns the same.
        let mut succeeded = events.to_vec();
        for e in &mut succeeded {
            e.meta.tool_failed = None;
        }
        let plain = day(&succeeded);
        assert_eq!(plain.fix_loops, 0);
        assert_eq!((plain.hand, plain.ai, plain.away), (d.hand, d.ai, d.away));
    }

    #[test]
    fn commits_add_up_who_wrote_the_lines() {
        let commit = |secs, agent, typed| {
            let mut c =
                Event::new(ts(secs), Source::Git, EventKind::Commit).with_project(Some("a".into()));
            c.meta.agent_lines = Some(agent);
            c.meta.typed_lines = Some(typed);
            c
        };
        // A commit from before typed lines were tracked: its "own" lines weren't proven
        // yours, so it counts for neither side.
        let mut old = commit(300, 7, 0);
        old.meta.typed_lines = None;
        old.meta.own_lines = Some(500);
        let d = day(&[commit(100, 40, 10), commit(200, 5, 25), old]);
        assert_eq!((d.agent_lines, d.own_lines), (45, 35));
        assert_eq!(
            (d.projects[0].agent_lines, d.projects[0].own_lines),
            (45, 35)
        );
    }

    #[test]
    fn tokens_are_priced_and_markers_kept() {
        let mut fin = ev(EventKind::AgentRunFinished, 500, "a", "s1");
        fin.meta.model = Some("claude-opus-5-5".into());
        fin.meta.output_tokens = Some(1_000_000);
        let mut note = Event::new(ts(600), Source::Desktop, EventKind::CheckinAnswered);
        note.meta.checkin_kind = Some(CheckinKind::Note);
        note.meta.checkin_text = Some("switched to sqlx".into());
        let mut commit = Event::new(ts(700), Source::ClaudeCode, EventKind::Commit);
        commit.meta.commit_hash = Some("abc1234".into());
        let d = day(&[fin, note, commit]);
        assert_eq!(d.tokens.output, 1_000_000);
        assert!((d.cost_usd - 20.0).abs() < 1e-9);
        // The project the run belonged to carries the same tokens and price.
        assert_eq!(d.projects[0].project.as_deref(), Some("a"));
        assert_eq!(d.projects[0].tokens.output, 1_000_000);
        assert!((d.projects[0].cost_usd - 20.0).abs() < 1e-9);
        assert_eq!(d.markers.len(), 2);
        assert_eq!(d.markers[0].kind, MarkerKind::Note);
        assert_eq!(d.markers[0].text.as_deref(), Some("switched to sqlx"));
        assert!(d.markers[1].by_agent);
        assert_eq!(d.commits, 1);
    }

    #[test]
    fn usage_is_kept_by_model_and_agent_and_adds_up_to_the_day() {
        let run = |secs, source: Source, model: Option<&str>, input, output, read, write| {
            let mut e = Event::new(ts(secs), source, EventKind::AgentRunFinished)
                .with_project(Some("a".into()));
            e.meta.model = model.map(Into::into);
            e.meta.input_tokens = Some(input);
            e.meta.output_tokens = Some(output);
            e.meta.cache_read_tokens = Some(read);
            e.meta.cache_write_tokens = Some(write);
            e
        };
        let opus = Some("claude-opus-5-5");
        let d = day(&[
            run(100, Source::ClaudeCode, opus, 1_000_000, 0, 0, 0),
            run(200, Source::ClaudeCode, opus, 0, 1_000_000, 0, 0),
            run(
                300,
                Source::ClaudeCode,
                Some("claude-sonnet-5-5"),
                0,
                0,
                1_000_000,
                1_000_000,
            ),
            run(400, Source::codex(), Some("mystery-model"), 10, 20, 30, 40),
            run(500, Source::codex(), None, 1, 2, 3, 4),
            run(600, Source::cursor_agent(), Some("  "), 5, 0, 0, 0),
            // A run that reported no tokens is left out.
            run(700, Source::ClaudeCode, opus, 0, 0, 0, 0),
        ]);

        // Two priced models.
        let o = d.models["claude-opus-5-5"];
        assert_eq!(
            (o.runs, o.tokens.input, o.tokens.output),
            (2, 1_000_000, 1_000_000)
        );
        assert!((o.cost_usd.unwrap() - 24.0).abs() < 1e-9);
        let s = d.models["claude-sonnet-5-5"];
        assert_eq!(s.runs, 1);
        // 0.10 cache read + 2.50 cache write.
        assert!((s.cost_usd.unwrap() - 2.6).abs() < 1e-9);
        // 1M cache reads at 2.00 input instead of 0.10.
        assert!((s.cache_saved_usd.unwrap() - 1.9).abs() < 1e-9);
        assert_eq!(o.cache_saved_usd, Some(0.0));
        // A model without a price, and runs without a model, have no cost rather than $0.
        assert_eq!(d.models["mystery-model"].cost_usd, None);
        assert_eq!(d.models["mystery-model"].cache_saved_usd, None);
        let u = d.models[UNKNOWN_MODEL];
        assert_eq!((u.runs, u.tokens.input, u.cost_usd), (2, 6, None));
        assert_eq!(d.models.len(), 4);

        // Agents, keyed by source.
        let cc = d.agents["claude_code"];
        assert_eq!(cc.runs, 3);
        assert!((cc.cost_usd.unwrap() - 26.6).abs() < 1e-9);
        assert_eq!(d.agents["codex"].runs, 2);
        assert_eq!(d.agents["codex"].cost_usd, None);
        assert_eq!(d.agents["cursor_agent"].tokens.input, 5);
        assert_eq!(d.agents.len(), 3);

        // Each breakdown adds up to the day.
        for rows in [&d.models, &d.agents] {
            let mut t = Tokens::default();
            for r in rows.values() {
                t.add(&r.tokens);
            }
            assert_eq!(t, d.tokens);
            assert_eq!(rows.values().map(|r| r.runs).sum::<u32>(), 6);
            let cost: f64 = rows.values().filter_map(|r| r.cost_usd).sum();
            assert!((cost - d.cost_usd).abs() < 1e-9, "{cost} vs {}", d.cost_usd);
        }
        assert!((d.cost_usd - 26.6).abs() < 1e-9);
    }

    #[test]
    fn merging_adds_usage_rows() {
        let row = |runs, output, cost_usd| UsageRow {
            runs,
            tokens: Tokens {
                output,
                ..Tokens::default()
            },
            cost_usd,
            cache_saved_usd: cost_usd.map(|c| c / 4.0),
        };
        let mut a = DayRollup::default();
        a.models
            .insert("claude-opus-5-5".into(), row(1, 10, Some(1.0)));
        a.models.insert("gpt-5".into(), row(1, 5, None));
        a.agents.insert("claude_code".into(), row(1, 10, Some(1.0)));
        let mut b = DayRollup::default();
        b.models
            .insert("claude-opus-5-5".into(), row(2, 20, Some(2.0)));
        b.models.insert("gpt-5".into(), row(1, 5, None));
        b.agents.insert("codex".into(), row(1, 5, None));
        a.merge(&b);
        assert_eq!(a.models["claude-opus-5-5"], row(3, 30, Some(3.0)));
        assert_eq!(a.models["gpt-5"], row(2, 10, None));
        assert_eq!(a.agents["claude_code"], row(1, 10, Some(1.0)));
        assert_eq!(a.agents["codex"], row(1, 5, None));
        // Older rollups without the maps still parse.
        let old: DayRollup = serde_json::from_str(
            &serde_json::to_string(&DayRollup::default())
                .unwrap()
                .replace(r#","models":{},"agents":{}"#, ""),
        )
        .unwrap();
        assert!(old.models.is_empty() && old.agents.is_empty());
    }

    #[test]
    fn opencode_time_is_labelled_and_its_commits_are_the_agents() {
        let oc = |kind, secs| {
            let mut e =
                Event::new(ts(secs), Source::opencode(), kind).with_project(Some("a".into()));
            e.meta.session_hash = Some("s1".into());
            e
        };
        let mut commit = oc(EventKind::Commit, 1150);
        commit.meta.commit_hash = Some("abc1234".into());
        let d = day(&[
            oc(EventKind::PromptSubmitted, 1000),
            oc(EventKind::AgentRunStarted, 1000),
            oc(EventKind::ToolUsed, 1100),
            commit,
            oc(EventKind::AgentRunFinished, 1200),
        ]);
        assert!(d.tools.contains_key("OpenCode"));
        assert!(!d.tools.contains_key("Claude Code"));
        assert!(d.markers.iter().any(|m| m.by_agent));
    }

    #[test]
    fn watching_before_the_agents_first_event_is_still_that_agents() {
        let run = Event::new(ts(200), Source::opencode(), EventKind::ToolUsed);
        let sorted = [&run];
        let times = [ms(run.ts)];
        let iv = CreditedInterval {
            start: ts(0),
            end: ts(120),
            project: None,
            kind: CreditKind::Watching,
        };
        let (mut languages, mut tools) = (BTreeMap::new(), BTreeMap::new());
        attribute(
            &iv,
            (0, i64::MAX),
            &sorted,
            &times,
            &mut languages,
            &mut tools,
        );
        assert_eq!(
            tools.into_iter().collect::<Vec<_>>(),
            vec![("OpenCode".to_string(), 120)]
        );

        // No agent signal at all: no agent is named.
        let mut tools = BTreeMap::new();
        attribute(&iv, (0, i64::MAX), &[], &[], &mut languages, &mut tools);
        assert_eq!(
            tools.into_iter().collect::<Vec<_>>(),
            vec![("Agents".to_string(), 120)]
        );
    }

    #[test]
    fn hands_on_is_named_after_the_app_you_were_in() {
        let iv = CreditedInterval {
            start: ts(1000),
            end: ts(1060),
            project: None,
            kind: CreditKind::HandsOn,
        };
        let label = |events: &[Event]| {
            let sorted: Vec<&Event> = events.iter().collect();
            let times: Vec<i64> = sorted.iter().map(|e| ms(e.ts)).collect();
            let (mut languages, mut tools) = (BTreeMap::new(), BTreeMap::new());
            attribute(
                &iv,
                (0, i64::MAX),
                &sorted,
                &times,
                &mut languages,
                &mut tools,
            );
            tools.into_keys().collect::<Vec<_>>()
        };
        let input = |source, app: Option<&str>| {
            let mut e = Event::new(ts(1010), source, EventKind::UserActive);
            e.meta.app = app.map(str::to_string);
            e
        };
        let claude = Event::new(ts(900), Source::ClaudeCode, EventKind::ToolUsed);

        assert_eq!(label(&[input(Source::Daemon, Some("Zed"))]), ["Zed"]);
        assert_eq!(label(&[input(Source::Editor, Some("Cursor"))]), ["Cursor"]);
        // Typing in a terminal is the agent running there, else just the terminal.
        assert_eq!(
            label(&[claude.clone(), input(Source::Daemon, Some(app::TERMINAL))]),
            ["Claude Code"]
        );
        assert_eq!(
            label(&[input(Source::Daemon, Some(app::TERMINAL))]),
            ["Terminal"]
        );
        // Older events without an app.
        assert_eq!(
            label(&[claude, input(Source::Daemon, None)]),
            ["Claude Code"]
        );
        assert_eq!(label(&[input(Source::Editor, None)]), ["Editor"]);
        assert_eq!(
            label(&[input(Source::Daemon, None)]),
            ["Terminal or editor"]
        );
    }

    #[test]
    fn unattended_time_becomes_a_block_that_does_not_count() {
        let events = [
            ev(EventKind::PromptSubmitted, 1000, "a", "s1"),
            ev(EventKind::AgentRunStarted, 1000, "a", "s1"),
            ev(EventKind::ToolUsed, 1500, "a", "s1"),
            ev(EventKind::AgentRunFinished, 2000, "a", "s1"),
        ];
        let d = day(&events);
        assert_eq!(d.away, 700);
        let away: Vec<_> = d.blocks.iter().filter(|b| !b.counted).collect();
        assert_eq!(away.len(), 1);
        assert_eq!(away[0].end - away[0].start, 700_000);
    }

    #[test]
    fn nothing_before_the_day_starts() {
        let d = compute(&[], &cfg(), ts(100), ts(200), ts(50), "d");
        assert_eq!(
            d,
            DayRollup {
                date: "d".into(),
                ..DayRollup::default()
            }
        );
    }

    #[test]
    fn merging_adds_counts_and_interleaves_the_timeline() {
        let block = |start| Block {
            start,
            end: start + 60_000,
            counted: true,
            project: None,
            prompts: 1,
            seconds: 60,
        };
        let mut a = DayRollup {
            date: "2026-11-20".into(),
            prompts: 2,
            first_ts: Some(5_000),
            last_ts: Some(9_000),
            blocks: vec![block(5_000)],
            summary: Some("mine".into()),
            ..DayRollup::default()
        };
        a.project_mut(&Some("p".into())).prompts = 2;
        a.languages.insert("Rust".into(), 60);
        let mut b = DayRollup {
            date: "2026-11-20".into(),
            prompts: 3,
            commits: 1,
            cost_usd: 0.5,
            first_ts: Some(1_000),
            last_ts: Some(7_000),
            blocks: vec![block(1_000)],
            summary: Some("theirs".into()),
            ..DayRollup::default()
        };
        b.project_mut(&Some("p".into())).prompts = 3;
        b.project_mut(&Some("q".into())).commits = 1;
        b.languages.insert("Rust".into(), 30);
        b.tokens.output = 10;

        a.merge(&b);
        assert_eq!((a.prompts, a.commits, a.tokens.output), (5, 1, 10));
        assert_eq!(a.cost_usd, 0.5);
        assert_eq!((a.first_ts, a.last_ts), (Some(1_000), Some(9_000)));
        assert_eq!(
            a.blocks.iter().map(|b| b.start).collect::<Vec<_>>(),
            [1_000, 5_000]
        );
        assert_eq!(a.languages["Rust"], 90);
        assert_eq!(a.project_mut(&Some("p".into())).prompts, 5);
        assert_eq!(a.project_mut(&Some("q".into())).commits, 1);
        assert_eq!(a.summary.as_deref(), Some("mine"));
    }

    #[test]
    fn a_day_with_nothing_is_empty() {
        let mut d = DayRollup {
            date: "2026-11-20".into(),
            ..DayRollup::default()
        };
        assert!(d.is_empty());
        d.prompts = 1;
        assert!(!d.is_empty());
        let e = compute(&[], &cfg(), ts(0), ts(86_400), ts(90_000), "1970-01-01");
        assert!(e.is_empty());
    }
}
