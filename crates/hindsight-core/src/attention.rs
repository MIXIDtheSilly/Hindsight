//! Attention crediting.
//!
//! Hours only count while the human is paying attention. Every *human signal* (prompt,
//! editor activity, diff review, check-in answer, browser research, commit, or keyboard and
//! mouse input while an agent app is the focused window) opens or extends an attention
//! window of `N` seconds (default 35). The window closes early at a `FocusLost` event,
//! when the agent app is no longer the focused window (another app, or minimized), unless
//! it was only a glance: back in the agent app within [`GLANCE_SECS`] (a quick look at the
//! browser or a message) isn't leaving, and the focus loss is ignored.
//!
//! A prompt is only a human signal if one of your computers recorded keyboard or mouse
//! input in an agent app within [`PROMPT_INPUT_SECS`] of it: a script typing into the
//! agent's session while nobody is at the computer earns nothing. Usually that's the
//! prompt's own computer; when you drive an agent on one computer from another (SSH, or a
//! remote client such as T3 Code), it's the one you typed on.
//!
//! # Model
//! * `W` – union of `[t, min(t + N, next FocusLost after t)]` for every human signal, where
//!   glances don't count as focus losses.
//! * `H` – **Hands-on time**: the span between two consecutive human signals when the gap is
//!   at most `N` (a gap of exactly `N` still counts) and focus was not lost in between.
//!   There is no trailing credit after the last signal. Each span is attributed to the
//!   project of the later signal. While an agent is working, a gap with only keyboard or
//!   mouse input at both ends is not Hands-on: you were watching it (see Watching), unless
//!   you were writing your next prompt (see Reach).
//! * `A` – **agent runs**: from `AgentRunStarted` to `AgentRunFinished`, extended by
//!   `ToolUsed`. A run that never finishes (Claude Code does not fire `Stop` on interrupt)
//!   is closed at the earliest of: the next prompt in the same session, last agent
//!   activity + [`RUN_IDLE_TIMEOUT_SECS`], or `now`. A run that goes silent for longer
//!   than [`RUN_PAUSE_SECS`] (the computer slept, or the agent sat waiting on a question)
//!   pauses the same way: it ends at its last activity + [`RUN_IDLE_TIMEOUT_SECS`] and picks
//!   up again at its next activity.
//! * **Several agents at once**: you can keep an eye on two agents, switching between them,
//!   and all that time counts, but only once: the clock never runs faster than real time.
//!   Where runs overlap, the time is credited to the run whose session was prompted most
//!   recently (ties go to the run that started first), so its project gets it.
//! * **Watching** candidates = `(owned A ∩ W) − H`: an agent was working and you were
//!   there, hands off.
//! * **Confirmation**: a stretch of Watching only counts if you show you were there by
//!   doing something (any human signal) within [`CONFIRM_SECS`] after it ends: answering
//!   the agent, scrolling its output, reviewing the diff. Someone actually watching reacts
//!   quickly; someone on their phone comes back minutes later. Unconfirmed Watching is
//!   Unattended. Stretches still waiting for confirmation count as Unattended until the
//!   confirming signal arrives.
//! * **Unattended** = `A − confirmed Watching − H`: agent time nobody was watching. An agent
//!   that runs while another one's time is being credited isn't Unattended: you were there.
//! * **Contribution**: presence alone doesn't earn time for long. Keyboard and mouse input
//!   proves you're at the computer, not that you're working: someone scrolling while the
//!   agent builds the whole project is there, but isn't contributing. So every credited
//!   second (Hands-on and Watching) must lie within [`AttentionConfig::contribution_within`]
//!   (default [`DEFAULT_CONTRIBUTION_SECS`]) of a *contribution*, before or after it: a
//!   prompt, an edit, a diff review, an answer to Byte, research, your own commit (see
//!   [`Event::is_contribution`]). Agent time outside that is Unattended; presence outside it
//!   simply isn't counted.
//! * **Reach**: not every contribution is worth the same. A quick reply (a prompt or an
//!   answer to Byte of fewer than [`SUBSTANTIAL_TEXT_CHARS`] typed characters: "ok",
//!   "continue") only reaches [`QUICK_REPLY_SECS`] either side; otherwise you could keep
//!   the clock running by typing "continue" every few minutes. So does a prompt you had
//!   already sent within [`REPEAT_PROMPT_SECS`] ([`Repeats`]). An edit that says how much
//!   was typed (from the Hindsight editor extension) is judged the same way, so tapping a
//!   key now and then doesn't either. A prompt or an answer to Byte reaches back only as
//!   long as writing it takes ([`COMPOSE_CHARS_PER_SEC`]), and that time is Hands-on even
//!   while an agent works. See [`contribution_span`].
//! * **Reading**: when an agent run finishes, reading its result counts for a while even
//!   without a contribution, for as long as the result takes to read: the text it showed at
//!   [`READ_CHARS_PER_SEC`] and the lines it changed at [`READ_LINES_PER_SEC`], at least
//!   [`MIN_READ_SECS`], at most the contribution reach. Scrolling a two-line answer for ten
//!   minutes doesn't. See [`reading_time`].
//! * **Effort** = Hands-on (`H`) + Watching. **Total** = Effort + Unattended.
//!
//! Output intervals are sorted, never overlap, and are merged when they touch.

use std::cmp::Reverse;
use std::collections::{BTreeMap, HashMap};

use chrono::{DateTime, Duration, TimeZone, Utc};
use serde::{Deserialize, Serialize};

use crate::event::{CheckinKind, Event, EventKind};

/// Default attention window: how long after your last input a stretch still counts.
pub const DEFAULT_WINDOW_SECS: i64 = 35;

/// An agent run with no `Stop` is considered over this long after its last activity.
/// Independent of the attention window: it describes the agent, not the human.
pub const RUN_IDLE_TIMEOUT_SECS: i64 = 5 * 60;

/// A run with no agent activity for longer than this, even one that later finishes, wasn't
/// working through the silence: the computer was asleep (the agent's `Stop` only arrives
/// once it wakes), or the agent was waiting on a question nobody answered. Long enough for
/// a slow build or a long answer with no tool call in between.
pub const RUN_PAUSE_SECS: i64 = 15 * 60;

/// How long after a stretch of Watching you have to do something for it to count.
pub const CONFIRM_SECS: i64 = 20;

/// Time only counts this close to a contribution (before or after it). Long enough to read
/// the agent's result, think and write the next prompt; Byte asks a question before it runs
/// out while an agent is working, so someone actually following along keeps earning.
pub const DEFAULT_CONTRIBUTION_SECS: i64 = 5 * 60;

/// A prompt or Byte answer needs at least this many typed characters to reach the full
/// contribution window. "continue", "yes do it" and "ok" fall short; "fix the flaky login
/// test" doesn't.
pub const SUBSTANTIAL_TEXT_CHARS: u64 = 20;

/// How far a quick reply (shorter than [`SUBSTANTIAL_TEXT_CHARS`]) reaches, either side.
pub const QUICK_REPLY_SECS: i64 = 60;

/// How fast a prompt or an answer to Byte is assumed to be written, in characters per
/// second: typing speed, with pauses. Its reach back is the time that takes, from
/// [`QUICK_REPLY_SECS`] up to the full contribution window: a 40 character prompt took a
/// minute at most, not five. That time counts as Hands-on even while an agent is working.
pub const COMPOSE_CHARS_PER_SEC: u64 = 3;

/// A prompt you already sent (the same text, by its keyed hash) within this long counts as
/// a quick reply: pasting the same request again shows no new thought.
pub const REPEAT_PROMPT_SECS: i64 = 60 * 60;

/// How fast a finished run's reply is assumed to be read: the agent's visible text, in
/// characters per second (about 180 words a minute).
pub const READ_CHARS_PER_SEC: u64 = 15;

/// How fast the lines a finished run changed are assumed to be read, per second.
pub const READ_LINES_PER_SEC: u64 = 2;

/// Reading speed for runs that don't say how long their reply was (recorded before
/// `reply_len` was): output tokens per second. Output tokens also count the model's hidden
/// thinking and the code its tools wrote, so this overstates; it's kept only so old events
/// keep the reading time they had.
pub const READ_TOKENS_PER_SEC: u64 = 4;

/// Reading time after a finished run, however short its output (or if it isn't known).
pub const MIN_READ_SECS: i64 = 30;

/// A prompt only counts if one of your computers (normally its own) recorded keyboard or
/// mouse input in an agent app at most this long before or after it. Presence writes input at most every 15 seconds,
/// sampled every 5, so the key that sent the prompt shows up within 20 seconds; the rest is
/// slack for the hook firing a moment after the key.
pub const PROMPT_INPUT_SECS: i64 = 25;

/// Leaving the agent app is only a glance if you're back within this long: checking the
/// browser or a message for a few seconds and carrying on isn't leaving, so the focus loss
/// is ignored. Measured from the `FocusLost` (recorded up to 5 seconds after you switched,
/// see presence's sampling) to the first input back in the agent app, which presence
/// records right away.
pub const GLANCE_SECS: i64 = 15;

/// Version of the crediting logic in this module. **Bump it whenever a change here can
/// credit the same events differently.** The server stores the version (with its configured
/// windows) and recomputes everyone's stored time when it changes, so no minute stays
/// credited under rules that no longer apply.
pub const RULES_VERSION: u32 = 10;

/// How far after `e` credit may count, if `e` is a contribution: `full` (the configured
/// contribution window), or at most [`QUICK_REPLY_SECS`] for a quick reply. See
/// [`contribution_span`] for how far before it.
pub fn contribution_reach(e: &Event, full: Duration) -> Option<Duration> {
    contribution_span(e, full, false).map(|(_, after)| after)
}

/// How far before and after `e` credit may count, if `e` is a contribution. A quick reply,
/// or a prompt you already sent (`repeat`, see [`Repeats`]), reaches [`QUICK_REPLY_SECS`]
/// either side. Otherwise it reaches `full` after; before, a prompt or an answer to Byte
/// reaches only as far as writing it takes ([`COMPOSE_CHARS_PER_SEC`]), and anything else
/// (an edit, a review, a commit) reaches `full`.
pub fn contribution_span(e: &Event, full: Duration, repeat: bool) -> Option<(Duration, Duration)> {
    if !e.is_contribution() {
        return None;
    }
    let quick = full.min(Duration::seconds(QUICK_REPLY_SECS));
    if repeat || is_quick_reply(e) {
        return Some((quick, quick));
    }
    let before = match composed_len(e) {
        Some(len) => {
            let secs = i64::try_from(len / COMPOSE_CHARS_PER_SEC).unwrap_or(i64::MAX);
            Duration::seconds(secs.min(full.num_seconds())).clamp(quick, full)
        }
        None => full,
    };
    Some((before, full))
}

/// The length of what you wrote, for a prompt or an answer to Byte (or a note), if known.
fn composed_len(e: &Event) -> Option<u64> {
    let writes = match e.kind {
        EventKind::PromptSubmitted => true,
        EventKind::CheckinAnswered => matches!(
            e.meta.checkin_kind,
            Some(CheckinKind::Question | CheckinKind::Note)
        ),
        _ => false,
    };
    if !writes {
        return None;
    }
    e.meta.text_len.map(u64::from).or_else(|| {
        let text = e.meta.checkin_text.as_ref()?;
        Some(text.trim().chars().count() as u64)
    })
}

/// Prompts you had already sent: the same text (by its keyed hash) within
/// [`REPEAT_PROMPT_SECS`] before.
pub struct Repeats<'a> {
    sent: HashMap<&'a str, Vec<i64>>,
}

impl<'a> Repeats<'a> {
    pub fn new(events: impl IntoIterator<Item = &'a Event>) -> Self {
        let mut sent: HashMap<&str, Vec<i64>> = HashMap::new();
        for e in events {
            if let (EventKind::PromptSubmitted, Some(h)) = (e.kind, e.meta.content_hash.as_deref())
            {
                sent.entry(h).or_default().push(e.ts.timestamp_millis());
            }
        }
        for times in sent.values_mut() {
            times.sort_unstable();
        }
        Self { sent }
    }

    /// Whether `e` is a prompt you had already sent shortly before.
    pub fn is_repeat(&self, e: &Event) -> bool {
        if e.kind != EventKind::PromptSubmitted {
            return false;
        }
        let Some(times) = e
            .meta
            .content_hash
            .as_deref()
            .and_then(|h| self.sent.get(h))
        else {
            return false;
        };
        let t = e.ts.timestamp_millis();
        let i = times.partition_point(|&u| u < t);
        i > 0 && t - times[i - 1] <= REPEAT_PROMPT_SECS * 1000
    }
}

/// A prompt, an answer to Byte or an edit with too little typed text to show much thought.
/// Text of unknown length gets the benefit of the doubt; a snapshot isn't text at all, and
/// an edit is only judged when it says how much of it was typed (WakaTime heartbeats
/// don't). Stopping the agent is a single key, so it's always a quick reply: it shows you
/// were watching, and what you do next (usually a prompt) shows the thought.
pub(crate) fn is_quick_reply(e: &Event) -> bool {
    if e.is_interrupt() {
        return true;
    }
    let has_text = match e.kind {
        EventKind::PromptSubmitted => true,
        EventKind::EditorActivity => e.meta.typed_permille.is_some(),
        EventKind::CheckinAnswered => matches!(
            e.meta.checkin_kind,
            Some(CheckinKind::Question | CheckinKind::Note)
        ),
        _ => false,
    };
    let len = e.meta.text_len.map(u64::from).or_else(|| {
        let text = e.meta.checkin_text.as_ref()?;
        Some(text.trim().chars().count() as u64)
    });
    let Some(len) = len.filter(|_| has_text) else {
        return false;
    };
    let typed = match e.meta.typed_permille {
        Some(p) => len * u64::from(p.min(1000)) / 1000,
        None => len,
    };
    typed < SUBSTANTIAL_TEXT_CHARS
}

/// How long after `e` reading its result may count, if `e` is the end of an agent run that
/// changed `lines` lines: its reply at [`READ_CHARS_PER_SEC`] and its changes at
/// [`READ_LINES_PER_SEC`] (or, for a run that doesn't say how long its reply was, its
/// output tokens at [`READ_TOKENS_PER_SEC`]), between [`MIN_READ_SECS`] and `full`.
pub fn reading_time(e: &Event, full: Duration, lines: u64) -> Option<Duration> {
    if e.kind != EventKind::AgentRunFinished {
        return None;
    }
    let secs = match e.meta.reply_len {
        Some(chars) => u64::from(chars) / READ_CHARS_PER_SEC + lines / READ_LINES_PER_SEC,
        None => e.meta.output_tokens.unwrap_or(0) / READ_TOKENS_PER_SEC,
    };
    // Clamped before converting: `Duration::seconds` panics far below `i64::MAX`.
    let cap = full.num_seconds().max(MIN_READ_SECS);
    let secs = i64::try_from(secs).unwrap_or(cap).clamp(MIN_READ_SECS, cap);
    Some(Duration::seconds(secs).min(full))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AttentionConfig {
    /// Length of the attention window opened by each human signal.
    pub window: Duration,
    /// Watching only counts if a human signal follows within this long. `None` skips the
    /// check, which only makes sense for testing the window rules on their own.
    pub confirm_within: Option<Duration>,
    /// Credited time must lie within this long of a contribution ([`Event::is_contribution`]),
    /// before or after it. `None` lets presence alone earn time, which only makes sense for
    /// testing the other rules on their own.
    pub contribution_within: Option<Duration>,
    /// A prompt only counts if its computer recorded keyboard or mouse input within this
    /// long of it (see [`PROMPT_INPUT_SECS`]). `None` skips the check, which only makes
    /// sense for testing the other rules on their own.
    pub prompt_input_within: Option<Duration>,
}

impl Default for AttentionConfig {
    fn default() -> Self {
        Self::with_seconds(DEFAULT_WINDOW_SECS)
    }
}

impl AttentionConfig {
    /// A fixed window of `seconds` (at least one second), with the standard confirmation.
    pub fn with_seconds(seconds: i64) -> Self {
        Self {
            window: Duration::seconds(seconds.max(1)),
            confirm_within: Some(Duration::seconds(CONFIRM_SECS)),
            contribution_within: Some(Duration::seconds(DEFAULT_CONTRIBUTION_SECS)),
            prompt_input_within: Some(Duration::seconds(PROMPT_INPUT_SECS)),
        }
    }

    /// The same rules, but a prompt counts without input near it.
    pub fn without_prompt_input(self) -> Self {
        Self {
            prompt_input_within: None,
            ..self
        }
    }

    /// The same window, but Watching counts without needing confirmation.
    pub fn without_confirmation(self) -> Self {
        Self {
            confirm_within: None,
            ..self
        }
    }

    /// The same rules, with time counting only within `seconds` of a contribution
    /// (`0` turns the rule off).
    pub fn with_contribution_secs(self, seconds: i64) -> Self {
        Self {
            contribution_within: (seconds > 0).then(|| Duration::seconds(seconds)),
            ..self
        }
    }

    /// The same rules, but presence alone earns time (no contribution needed).
    pub fn without_contribution(self) -> Self {
        Self {
            contribution_within: None,
            ..self
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CreditKind {
    /// You were typing, clicking or prompting.
    HandsOn,
    /// An agent was working and you were there, hands off (and confirmed it afterwards).
    Watching,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CreditedInterval {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub project: Option<String>,
    pub kind: CreditKind,
}

impl CreditedInterval {
    pub fn seconds(&self) -> i64 {
        (self.end - self.start).num_seconds()
    }
}

/// Time within a single minute for one project: the unit the server stores for stats.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct MinuteBucket {
    /// Unix seconds, aligned to the start of the minute.
    pub minute: i64,
    pub project: Option<String>,
    /// Hands-on seconds.
    pub human_s: u32,
    /// Watching seconds.
    pub ai_s: u32,
    /// Unattended seconds (parallel agents unioned, so at most 60). Never counted.
    #[serde(default)]
    pub unattended_s: u32,
    pub checkins: u32,
}

// ---------------------------------------------------------------------------
// Interval-set helpers (milliseconds, half-open, sorted & merged)
// ---------------------------------------------------------------------------

type Span = (i64, i64);

fn merge(mut v: Vec<Span>) -> Vec<Span> {
    v.retain(|(s, e)| e > s);
    v.sort_unstable();
    let mut out: Vec<Span> = Vec::with_capacity(v.len());
    for (s, e) in v {
        match out.last_mut() {
            Some(last) if s <= last.1 => last.1 = last.1.max(e),
            _ => out.push((s, e)),
        }
    }
    out
}

fn intersect(a: &[Span], b: &[Span]) -> Vec<Span> {
    let (mut i, mut j) = (0, 0);
    let mut out = Vec::new();
    while i < a.len() && j < b.len() {
        let s = a[i].0.max(b[j].0);
        let e = a[i].1.min(b[j].1);
        if e > s {
            out.push((s, e));
        }
        if a[i].1 < b[j].1 {
            i += 1;
        } else {
            j += 1;
        }
    }
    out
}

fn subtract(a: &[Span], b: &[Span]) -> Vec<Span> {
    let mut out = Vec::new();
    for &(s, e) in a {
        let mut cur = s;
        let first = b.partition_point(|&(_, be)| be <= s);
        for &(bs, be) in &b[first..] {
            if bs >= e {
                break;
            }
            if bs > cur {
                out.push((cur, bs));
            }
            cur = cur.max(be);
            if cur >= e {
                break;
            }
        }
        if cur < e {
            out.push((cur, e));
        }
    }
    out
}

fn from_ms(ms: i64) -> DateTime<Utc> {
    Utc.timestamp_millis_opt(ms).single().unwrap_or_default()
}

// ---------------------------------------------------------------------------
// Crediting
// ---------------------------------------------------------------------------

struct Run {
    start: i64,
    last: i64,
    project: Option<String>,
}

type Segs = Vec<(Span, Option<String>)>;

/// A finished (or force-closed) agent run.
struct RunSeg {
    span: Span,
    project: Option<String>,
    session: Option<String>,
}

/// Processing order for events that share a timestamp: close runs before opening new ones.
fn rank(kind: EventKind) -> u8 {
    match kind {
        EventKind::AgentRunFinished => 0,
        EventKind::PromptSubmitted => 1,
        EventKind::AgentRunStarted => 2,
        _ => 3,
    }
}

fn close_run(run: Run, end: i64, session: Option<String>, runs: &mut Vec<RunSeg>) {
    runs.push(RunSeg {
        span: (run.start, end.max(run.start)),
        project: run.project,
        session,
    });
}

/// Hands-on, Watching and Unattended time, computed together so they
/// always agree with each other.
struct Analysis {
    human: Segs,
    ai: Segs,
    unattended: Segs,
}

/// A human signal: when, on which device, for which project, and whether it was only
/// keyboard or mouse input (presence).
type Signal<'a> = (i64, Device, &'a Option<String>, bool);

/// Make spans non-overlapping: where they overlap, the one that started first keeps the
/// time (ties: the longer one). Nothing is counted twice.
fn disjoint(mut spans: Segs) -> Segs {
    spans.sort_by(|((s1, e1), _), ((s2, e2), _)| s1.cmp(s2).then(e2.cmp(e1)));
    let mut covered_to = i64::MIN;
    let mut out: Segs = Vec::with_capacity(spans.len());
    for ((s, e), project) in spans {
        // Everything before `s` was covered by spans that started earlier, so what is left
        // of this one is what lies past the furthest end so far.
        let start = s.max(covered_to);
        if e > start {
            out.push(((start, e), project));
            covered_to = e;
        }
    }
    out
}

/// The parts of `segs` that lie inside `keep` (sorted and merged), each keeping its project.
fn clip(segs: Segs, keep: &[Span]) -> Segs {
    segs.into_iter()
        .flat_map(|(span, project)| {
            intersect(&[span], keep)
                .into_iter()
                .map(move |s| (s, project.clone()))
        })
        .collect()
}

fn analyze(events: &[(Device, &Event)], cfg: &AttentionConfig, now: DateTime<Utc>) -> Analysis {
    let n = cfg.window.num_milliseconds().max(1);
    let now_ms = now.timestamp_millis();

    let mut tagged: Vec<(Device, &Event)> = events.to_vec();
    tagged.sort_by_key(|(_, e)| (e.ts.timestamp_millis(), rank(e.kind)));
    let sorted: Vec<&Event> = tagged.iter().map(|&(_, e)| e).collect();

    // Keyboard and mouse input in the agent app, per device, in time order.
    let mut inputs: HashMap<Device, Vec<i64>> = HashMap::new();
    for &(device, e) in tagged
        .iter()
        .filter(|(_, e)| e.kind == EventKind::UserActive)
    {
        inputs
            .entry(device)
            .or_default()
            .push(e.ts.timestamp_millis());
    }

    // --- focus loss closes attention early, on the device where it happened ------------
    // Unless it was a glance: back in the agent app on that device within GLANCE_SECS.
    let glance = GLANCE_SECS * 1000;
    let mut focus_lost: HashMap<Device, Vec<i64>> = HashMap::new();
    for &(device, e) in tagged
        .iter()
        .filter(|(_, e)| e.kind == EventKind::FocusLost)
    {
        let t = e.ts.timestamp_millis();
        let back = inputs.get(&device).and_then(|times| {
            let i = times.partition_point(|&u| u <= t);
            times.get(i).copied()
        });
        if back.is_none_or(|u| u - t > glance) {
            focus_lost.entry(device).or_default().push(t);
        }
    }
    // First focus loss on `device` strictly after `t`, or "never". Switching apps on your
    // laptop says nothing about whether you're still at your desktop.
    let next_focus_loss = |device: Device, t: i64| {
        let Some(times) = focus_lost.get(&device) else {
            return i64::MAX;
        };
        let i = times.partition_point(|&u| u <= t);
        times.get(i).copied().unwrap_or(i64::MAX)
    };

    // --- prompts nobody typed: no input near them ---------------------------------------
    // A script can type into an agent's session (or a terminal multiplexer can) while
    // nobody is at the computer. Such a prompt is no human signal at all, like one handed
    // to a headless agent.
    //
    // The input may be on another of your devices: an agent on your desktop driven from
    // your laptop (an SSH session, or a remote client such as T3 Code) records the prompt on
    // the desktop, where its hooks run, and the typing on the laptop. The prompt is then
    // the laptop's signal: leaving the app there closes its window. Input on its own
    // computer is preferred, then the nearest input elsewhere. This lets nothing through
    // that a single computer doesn't already allow: someone must be at one of your
    // computers, in an agent app, right then.
    let typed_on = |device: Device, e: &Event| -> Option<Device> {
        let Some(within) = cfg.prompt_input_within else {
            return Some(device);
        };
        if e.kind != EventKind::PromptSubmitted {
            return Some(device);
        }
        let (t, w) = (e.ts.timestamp_millis(), within.num_milliseconds());
        // Distance from `t` to the nearest input within `w` on `d`, if any.
        let nearest = |d: Device| {
            let times = inputs.get(&d)?;
            let i = times.partition_point(|&u| u < t.saturating_sub(w));
            times[i..]
                .iter()
                .take_while(|&&u| u <= t.saturating_add(w))
                .map(|&u| (u - t).abs())
                .min()
        };
        if nearest(device).is_some() {
            return Some(device);
        }
        inputs
            .keys()
            .filter(|&&d| d != device)
            .filter_map(|&d| nearest(d).map(|gap| (gap, d)))
            .min()
            .map(|(_, d)| d)
    };
    let typed = |device: Device, e: &Event| typed_on(device, e).is_some();

    // --- human signals -> H and W -------------------------------------------------
    let signals: Vec<Signal> = tagged
        .iter()
        .filter(|&&(_, e)| e.is_human_signal())
        .filter_map(|&(d, e)| {
            let d = typed_on(d, e)?;
            let presence = e.kind == EventKind::UserActive;
            Some((e.ts.timestamp_millis(), d, &e.project, presence))
        })
        .collect();

    // --- contributions: credit only counts near one (before or after) ------------------
    // Across devices: a prompt on your laptop shows you're working at your desktop too. A
    // finished run's result also takes a while to read, which counts after it: its reply,
    // and the lines it changed in its session since that session's last run ended.
    let repeats = Repeats::new(sorted.iter().copied());
    let mut session_lines: HashMap<&Option<String>, u64> = HashMap::new();
    let near_contribution: Option<Vec<Span>> = cfg.contribution_within.map(|c| {
        let full = c.max(Duration::milliseconds(1));
        let mut spans = Vec::new();
        for &(d, e) in &tagged {
            let t = e.ts.timestamp_millis();
            let lines = session_lines.entry(&e.meta.session_hash).or_default();
            if e.kind == EventKind::ToolUsed {
                *lines += u64::from(e.meta.lines_added.unwrap_or(0))
                    + u64::from(e.meta.lines_removed.unwrap_or(0));
            }
            let span = typed(d, e)
                .then(|| contribution_span(e, full, repeats.is_repeat(e)))
                .flatten();
            if let Some((before, after)) = span {
                let before = before.num_milliseconds().max(1);
                let after = after.num_milliseconds().max(1);
                spans.push((t.saturating_sub(before), t.saturating_add(after)));
            } else if let Some(r) = reading_time(e, full, *lines) {
                spans.push((t, t.saturating_add(r.num_milliseconds())));
            }
            if e.kind == EventKind::AgentRunFinished {
                *lines = 0;
            }
        }
        merge(spans)
    });

    let window: Vec<Span> = merge(
        signals
            .iter()
            .map(|&(t, d, _, _)| (t, t.saturating_add(n).min(next_focus_loss(d, t))))
            .collect(),
    );
    // Agent time outside it can't be Watching: it falls to Unattended below.
    let window = match &near_contribution {
        Some(near) => intersect(&window, near),
        None => window,
    };

    // A gap of at most `n` counts as Hands-on unless you left the agent app in between, on
    // the device the gap started on. Gaps are taken between consecutive inputs on any
    // device, and between consecutive inputs on the same device, so activity on your laptop
    // never interrupts a stretch at your desktop. While an agent works, a gap with only
    // keyboard or mouse input at both ends isn't Hands-on: you were there, watching it, and
    // it can count as Watching below. Unless you were writing your next prompt (or an answer
    // to Byte) then: the time it takes to write ([`COMPOSE_CHARS_PER_SEC`]) before you sent
    // it is Hands-on.
    let runs = collect_runs(&sorted, now_ms);
    let n_full = cfg
        .contribution_within
        .unwrap_or(Duration::seconds(DEFAULT_CONTRIBUTION_SECS))
        .num_milliseconds();
    let composing: Vec<Span> = merge(
        tagged
            .iter()
            .filter(|&&(d, e)| typed(d, e) && !is_quick_reply(e) && !repeats.is_repeat(e))
            .filter_map(|&(_, e)| {
                let secs = composed_len(e)? / COMPOSE_CHARS_PER_SEC;
                let ms = i64::try_from(secs.saturating_mul(1000)).unwrap_or(i64::MAX);
                let t = e.ts.timestamp_millis();
                Some((t.saturating_sub(ms.min(n_full)), t))
            })
            .collect(),
    );
    let only_watching = subtract(&merge(runs.iter().map(|r| r.span).collect()), &composing);
    let mut spans: Segs = Vec::new();
    let mut gap = |(a, da, pa, qa): Signal, (b, _, pb, qb): Signal| {
        if b - a > 0 && b - a <= n && next_focus_loss(da, a) >= b {
            let project = pb.clone().or_else(|| pa.clone());
            if qa && qb {
                for sp in subtract(&[(a, b)], &only_watching) {
                    spans.push((sp, project.clone()));
                }
            } else {
                spans.push(((a, b), project));
            }
        }
    };
    for pair in signals.windows(2) {
        gap(pair[0], pair[1]);
    }
    let mut last_on: HashMap<Device, Signal> = HashMap::new();
    for &sig in &signals {
        if let Some(prev) = last_on.insert(sig.1, sig) {
            gap(prev, sig);
        }
    }
    let human = disjoint(spans);
    let human = match &near_contribution {
        Some(near) => clip(human, near),
        None => human,
    };
    let human_set = merge(human.iter().map(|(s, _)| *s).collect());

    // --- agent runs, and which one you were watching -----------------------------------
    let mut prompts: HashMap<&Option<String>, Vec<i64>> = HashMap::new();
    for e in sorted
        .iter()
        .filter(|e| e.kind == EventKind::PromptSubmitted)
    {
        prompts
            .entry(&e.meta.session_hash)
            .or_default()
            .push(e.ts.timestamp_millis());
    }
    let owned = owned_pieces(&runs, &prompts);

    // --- Watching candidates = (owned A ∩ W) − H; attended = owned A ∩ W ----------------
    // Split at every human signal, so each piece is confirmed by the signal that ends it:
    // keyboard or mouse input while an agent works falls inside Watching (see the gaps
    // above), and shows you were there up to that moment.
    let signal_times: Vec<i64> = signals.iter().map(|&(t, _, _, _)| t).collect();
    let mut candidates: Vec<(Span, usize)> = Vec::new();
    for (piece, i) in owned {
        let inside = intersect(&[piece], &window);
        for sp in subtract(&inside, &human_set) {
            candidates.extend(split_at(sp, &signal_times).into_iter().map(|sp| (sp, i)));
        }
    }

    // --- keep only the Watching you confirmed ------------------------------------------
    let keep = confirmed(&candidates, &signal_times, cfg.confirm_within);
    let ai: Segs = candidates
        .into_iter()
        .zip(keep)
        .filter(|&(_, ok)| ok)
        .map(|((sp, i), _)| (sp, runs[i].project.clone()))
        .collect();

    // --- unattended = A − credited -----------------------------------------------------
    // Agent time while nothing counted. An agent working while you're busy with another one
    // (switching between the two) isn't unattended: you were right there.
    let credited = merge(
        human_set
            .iter()
            .chain(ai.iter().map(|(sp, _)| sp))
            .copied()
            .collect(),
    );
    let unattended: Segs = runs
        .iter()
        .flat_map(|run| {
            subtract(&[run.span], &credited)
                .into_iter()
                .map(|sp| (sp, run.project.clone()))
        })
        .collect();

    Analysis {
        human,
        ai,
        unattended,
    }
}

/// `span` cut at each of the sorted `times` strictly inside it.
fn split_at((start, end): Span, times: &[i64]) -> Vec<Span> {
    let first = times.partition_point(|&t| t <= start);
    let mut out = Vec::new();
    let mut from = start;
    for &t in times[first..].iter().take_while(|&&t| t < end) {
        if t > from {
            out.push((from, t));
            from = t;
        }
    }
    out.push((from, end));
    out
}

/// Which Watching candidates were confirmed by a human signal soon enough afterwards.
///
/// No human signal falls strictly inside a candidate (candidates are split at every one),
/// so candidates sharing the same *next* signal belong to one hands-off stretch, even when
/// it is split across runs or projects. The stretch is judged as a whole: the
/// next signal must come within `within` of where its last piece ends.
fn confirmed(candidates: &[(Span, usize)], signals: &[i64], within: Option<Duration>) -> Vec<bool> {
    let Some(within) = within else {
        return vec![true; candidates.len()];
    };
    let within = within.num_milliseconds();
    let next_signal = |end: i64| signals.partition_point(|&t| t < end);

    let mut stretch_end: HashMap<usize, i64> = HashMap::new();
    for &((_, e), _) in candidates {
        let end = stretch_end.entry(next_signal(e)).or_insert(e);
        *end = (*end).max(e);
    }
    candidates
        .iter()
        .map(|&((_, e), _)| {
            let k = next_signal(e);
            signals
                .get(k)
                .is_some_and(|&t| t - stretch_end[&k] <= within)
        })
        .collect()
}

/// Split the union of all runs into disjoint pieces, each owned by exactly one run: the
/// one whose session was prompted most recently at that moment (ties go to the earlier
/// start). Returns `(piece, run index)` sorted by time.
fn owned_pieces(
    runs: &[RunSeg],
    prompts: &HashMap<&Option<String>, Vec<i64>>,
) -> Vec<(Span, usize)> {
    let mut cuts: Vec<i64> = runs.iter().flat_map(|r| [r.span.0, r.span.1]).collect();
    cuts.extend(prompts.values().flatten().copied());
    cuts.sort_unstable();
    cuts.dedup();

    let last_prompt = |session: &Option<String>, at: i64| -> Option<i64> {
        let times = prompts.get(session)?;
        let i = times.partition_point(|&p| p <= at);
        i.checked_sub(1).map(|i| times[i])
    };

    let mut out: Vec<(Span, usize)> = Vec::new();
    for w in cuts.windows(2) {
        let (a, b) = (w[0], w[1]);
        // `runs` is sorted by start, so stop at the first run that starts after `a`.
        let owner = runs
            .iter()
            .enumerate()
            .take_while(|(_, r)| r.span.0 <= a)
            .filter(|(_, r)| r.span.1 >= b)
            .max_by_key(|(i, r)| (last_prompt(&r.session, a), Reverse(r.span.0), Reverse(*i)))
            .map(|(i, _)| i);
        if let Some(i) = owner {
            match out.last_mut() {
                Some((sp, j)) if *j == i && sp.1 == a => sp.1 = b,
                _ => out.push(((a, b), i)),
            }
        }
    }
    out
}

/// Turn a list of events (any order) into credited intervals.
///
/// `now` bounds runs that are still open, so credit never extends into the future.
pub fn credit(
    events: &[Event],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> Vec<CreditedInterval> {
    breakdown(events, cfg, now).0
}

/// Which computer an event came from. Only matters where several devices are merged (the
/// server): switching apps on one device closes attention windows opened on that device
/// only. A single computer uses [`LOCAL_DEVICE`] for everything.
pub type Device = u32;
pub const LOCAL_DEVICE: Device = 0;

fn local(events: &[Event]) -> Vec<(Device, &Event)> {
    events.iter().map(|e| (LOCAL_DEVICE, e)).collect()
}

/// [`credit`] and [`unattended_runs`] from a single pass over one device's events.
pub fn breakdown(
    events: &[Event],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> (Vec<CreditedInterval>, Vec<UnattendedRun>) {
    breakdown_devices(&local(events), cfg, now)
}

/// [`breakdown`] for events from several devices of the same person, counted together.
pub fn breakdown_devices(
    events: &[(Device, &Event)],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> (Vec<CreditedInterval>, Vec<UnattendedRun>) {
    let Analysis {
        human,
        ai,
        unattended,
    } = analyze(events, cfg, now);
    (assemble(human, ai), to_unattended(unattended))
}

fn assemble(human_segs: Segs, ai_segs: Segs) -> Vec<CreditedInterval> {
    // --- assemble, sort, merge touching neighbours ------------------------------------
    let mut all: Vec<CreditedInterval> = human_segs
        .into_iter()
        .map(|(sp, p)| (sp, p, CreditKind::HandsOn))
        .chain(
            ai_segs
                .into_iter()
                .map(|(sp, p)| (sp, p, CreditKind::Watching)),
        )
        .filter(|((s, e), _, _)| e > s)
        .map(|((s, e), project, kind)| CreditedInterval {
            start: from_ms(s),
            end: from_ms(e),
            project,
            kind,
        })
        .collect();
    all.sort_by_key(|i| (i.start, i.end));

    let mut out: Vec<CreditedInterval> = Vec::with_capacity(all.len());
    for iv in all {
        let touching = out
            .iter_mut()
            .rev()
            .take(4)
            .find(|l| l.kind == iv.kind && l.project == iv.project && l.end == iv.start);
        match touching {
            Some(last) => last.end = iv.end,
            None => out.push(iv),
        }
    }
    out
}

/// A span during which an agent was running while the human was *not* paying attention.
/// It is never credited.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UnattendedRun {
    pub start: DateTime<Utc>,
    pub end: DateTime<Utc>,
    pub project: Option<String>,
}

/// Agent time nobody was watching: run time while nothing was credited (outside every
/// attention window, or Watching you never confirmed).
///
/// Together with [`credit`] this splits all agent run time into counted and not counted,
/// so people can see how much of the agent's work happened while they were away. Spans
/// from parallel sessions may overlap; callers that sum them should take the union.
pub fn unattended_runs(
    events: &[Event],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> Vec<UnattendedRun> {
    breakdown(events, cfg, now).1
}

fn to_unattended(segs: Segs) -> Vec<UnattendedRun> {
    segs.into_iter()
        .filter(|((s, e), _)| e > s)
        .map(|((s, e), project)| UnattendedRun {
            start: from_ms(s),
            end: from_ms(e),
            project,
        })
        .collect()
}

/// Build agent runs from time-sorted events, sorted by start.
fn collect_runs(sorted: &[&Event], now_ms: i64) -> Vec<RunSeg> {
    let n = RUN_IDLE_TIMEOUT_SECS * 1000;
    let pause = RUN_PAUSE_SECS * 1000;
    let mut open: HashMap<Option<String>, Run> = HashMap::new();
    let mut runs: Vec<RunSeg> = Vec::new();

    for e in sorted {
        let t = e.ts.timestamp_millis();
        let key = e.meta.session_hash.clone();
        match e.kind {
            EventKind::AgentRunStarted => {
                if let Some(prev) = open.remove(&key) {
                    let end = (prev.last + n).min(t);
                    close_run(prev, end, key.clone(), &mut runs);
                }
                open.insert(
                    key,
                    Run {
                        start: t,
                        last: t,
                        project: e.project.clone(),
                    },
                );
            }
            EventKind::ToolUsed => {
                // Silent too long: the run paused, and resumes now.
                if open.get(&key).is_some_and(|run| t - run.last > pause) {
                    if let Some(paused) = open.remove(&key) {
                        let end = paused.last + n;
                        let resumed = Run {
                            start: t,
                            last: t,
                            project: paused.project.clone(),
                        };
                        open.insert(key.clone(), resumed);
                        close_run(paused, end, key.clone(), &mut runs);
                    }
                }
                let run = open.entry(key).or_insert_with(|| Run {
                    start: t,
                    last: t,
                    project: e.project.clone(),
                });
                run.last = run.last.max(t);
                if run.project.is_none() {
                    run.project = e.project.clone();
                }
            }
            EventKind::AgentRunFinished => {
                if let Some(run) = open.remove(&key) {
                    // A `Stop` long after the last activity (the computer slept through it)
                    // doesn't stretch the run over the silence.
                    let end = if t - run.last > pause {
                        run.last + n
                    } else {
                        t
                    };
                    close_run(run, end, key, &mut runs);
                }
            }
            EventKind::PromptSubmitted => {
                // A new prompt while a run is open means Stop never fired.
                if let Some(prev) = open.remove(&key) {
                    let end = (prev.last + n).min(t);
                    close_run(prev, end, key, &mut runs);
                }
            }
            _ => {}
        }
    }
    for (key, run) in open {
        let end = (run.last + n).min(now_ms);
        close_run(run, end, key, &mut runs);
    }
    runs.sort_by(|a, b| a.span.cmp(&b.span).then_with(|| a.session.cmp(&b.session)));
    runs
}

/// Split credited intervals and unattended spans into per-minute buckets (plus check-in
/// counts from `events`).
pub fn minute_buckets<'a>(
    intervals: &[CreditedInterval],
    unattended: &[UnattendedRun],
    events: impl IntoIterator<Item = &'a Event>,
) -> Vec<MinuteBucket> {
    const MIN_MS: i64 = 60_000;
    // (minute_start_ms, project) -> (human_ms, ai_ms, checkins)
    let mut acc: BTreeMap<(i64, Option<String>), (i64, i64, u32)> = BTreeMap::new();
    // Unattended spans of parallel agents overlap, so collect them and union per minute.
    let mut away: BTreeMap<(i64, Option<String>), Vec<Span>> = BTreeMap::new();
    for run in unattended {
        let (mut s, e) = (run.start.timestamp_millis(), run.end.timestamp_millis());
        while s < e {
            let minute = s.div_euclid(MIN_MS) * MIN_MS;
            let chunk_end = e.min(minute + MIN_MS);
            away.entry((minute, run.project.clone()))
                .or_default()
                .push((s, chunk_end));
            s = chunk_end;
        }
    }
    let away: BTreeMap<(i64, Option<String>), i64> = away
        .into_iter()
        .map(|(k, spans)| (k, merge(spans).iter().map(|(s, e)| e - s).sum()))
        .collect();
    for key in away.keys() {
        acc.entry(key.clone()).or_default();
    }

    for iv in intervals {
        let (mut s, e) = (iv.start.timestamp_millis(), iv.end.timestamp_millis());
        while s < e {
            let minute = s.div_euclid(MIN_MS) * MIN_MS;
            let chunk_end = e.min(minute + MIN_MS);
            let entry = acc.entry((minute, iv.project.clone())).or_default();
            match iv.kind {
                CreditKind::HandsOn => entry.0 += chunk_end - s,
                CreditKind::Watching => entry.1 += chunk_end - s,
            }
            s = chunk_end;
        }
    }
    for ev in events
        .into_iter()
        .filter(|e| e.kind == EventKind::CheckinAnswered)
    {
        let minute = ev.ts.timestamp_millis().div_euclid(MIN_MS) * MIN_MS;
        acc.entry((minute, ev.project.clone())).or_default().2 += 1;
    }

    acc.into_iter()
        .map(|((minute, project), (h, a, checkins))| {
            let human_s = ((h + 500) / 1000).min(60);
            let ai_s = ((a + 500) / 1000).min(60 - human_s);
            let away_ms = away.get(&(minute, project.clone())).copied().unwrap_or(0);
            let unattended_s = ((away_ms + 500) / 1000).min(60);
            MinuteBucket {
                minute: minute / 1000,
                project,
                human_s: human_s as u32,
                ai_s: ai_s as u32,
                unattended_s: unattended_s as u32,
                checkins,
            }
        })
        // Sub-second blips round to nothing; don't store empty buckets.
        .filter(|b| b.human_s > 0 || b.ai_s > 0 || b.unattended_s > 0 || b.checkins > 0)
        .collect()
}

/// Convenience: events -> credited and unattended time -> minute buckets.
pub fn build_buckets(
    events: &[Event],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> Vec<MinuteBucket> {
    build_buckets_devices(&local(events), cfg, now)
}

/// [`build_buckets`] for events from several devices of the same person.
pub fn build_buckets_devices(
    events: &[(Device, &Event)],
    cfg: &AttentionConfig,
    now: DateTime<Utc>,
) -> Vec<MinuteBucket> {
    let (credited, unattended) = breakdown_devices(events, cfg, now);
    minute_buckets(&credited, &unattended, events.iter().map(|&(_, e)| e))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::event::Source;
    use CreditKind::{HandsOn as H, Watching as Ai};
    use EventKind::*;

    const FAR: i64 = 1_000_000;

    /// Most tests use a round 300s window so the arithmetic stays readable, and test the
    /// window rules on their own. Confirmation and contribution have their own sections.
    fn cfg() -> AttentionConfig {
        AttentionConfig::with_seconds(300)
            .without_confirmation()
            .without_contribution()
            .without_prompt_input()
    }

    fn unattended(events: &[Event]) -> Vec<(i64, i64)> {
        unattended_runs(events, &cfg(), ts(FAR))
            .into_iter()
            .map(|r| (r.start.timestamp(), r.end.timestamp()))
            .collect()
    }

    #[test]
    fn unattended_is_the_run_outside_the_window() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 500),
            ev(AgentRunFinished, 1000),
        ];
        assert_eq!(unattended(&events), [(300, 1000)]);
    }

    #[test]
    fn unattended_is_empty_while_you_keep_reopening_the_window() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(DiffReviewed, 250),
            ev(DiffReviewed, 500),
            ev(AgentRunFinished, 700),
        ];
        // Windows chain 0-300, 250-550, 500-800, which covers the whole run.
        assert!(unattended(&events).is_empty());
    }

    #[test]
    fn unattended_plus_credited_covers_the_whole_run() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(EditorActivity, 120),
            ev(ToolUsed, 600),
            ev(AgentRunFinished, 1000),
        ];
        let cfg = cfg();
        let credited: i64 = credit(&events, &cfg, ts(FAR))
            .iter()
            .filter(|i| i.kind == Ai)
            .map(CreditedInterval::seconds)
            .sum();
        let away: i64 = unattended(&events).iter().map(|(s, e)| e - s).sum();
        // Human time overlaps the run (0..120), so the run (1000s) splits as
        // human 120 + assisted + away.
        let human: i64 = credit(&events, &cfg, ts(FAR))
            .iter()
            .filter(|i| i.kind == H)
            .map(CreditedInterval::seconds)
            .sum();
        assert_eq!(human + credited + away, 1000);
    }

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }
    fn ev(kind: EventKind, secs: i64) -> Event {
        Event::new(ts(secs), Source::ClaudeCode, kind)
    }
    fn evp(kind: EventKind, secs: i64, project: &str) -> Event {
        ev(kind, secs).with_project(Some(project.to_string()))
    }
    fn evs(kind: EventKind, secs: i64, session: &str) -> Event {
        ev(kind, secs).with_session(session)
    }
    trait WithSession {
        fn with_session(self, session: &str) -> Self;
    }
    impl WithSession for Event {
        fn with_session(mut self, session: &str) -> Self {
            self.meta.session_hash = Some(session.to_string());
            self
        }
    }
    fn run(events: &[Event]) -> Vec<(CreditKind, i64, i64)> {
        run_with(events, &cfg(), FAR)
    }
    fn run_with(
        events: &[Event],
        cfg: &AttentionConfig,
        now_secs: i64,
    ) -> Vec<(CreditKind, i64, i64)> {
        let out = credit(events, cfg, ts(now_secs));
        // invariant: sorted and never overlapping
        let mut by_time = out.clone();
        by_time.sort_by_key(|i| i.start);
        for w in by_time.windows(2) {
            assert!(w[0].end <= w[1].start, "overlap: {out:?}");
        }
        out.iter()
            .map(|i| (i.kind, i.start.timestamp(), i.end.timestamp()))
            .collect()
    }
    fn total(out: &[(CreditKind, i64, i64)], kind: CreditKind) -> i64 {
        out.iter()
            .filter(|(k, _, _)| *k == kind)
            .map(|(_, s, e)| e - s)
            .sum()
    }

    #[test]
    fn empty_input() {
        assert!(run(&[]).is_empty());
    }

    #[test]
    fn lone_signal_earns_nothing() {
        assert!(run(&[ev(PromptSubmitted, 0)]).is_empty());
    }

    #[test]
    fn continuous_activity_merges_into_one_interval() {
        let events = [
            ev(EditorActivity, 0),
            ev(EditorActivity, 60),
            ev(EditorActivity, 120),
        ];
        assert_eq!(run(&events), vec![(H, 0, 120)]);
    }

    #[test]
    fn idle_gap_longer_than_window_splits_time() {
        let events = [
            ev(EditorActivity, 0),
            ev(EditorActivity, 60),
            ev(EditorActivity, 361),
        ];
        // 60 -> 361 is a 301s gap: not credited. The last signal stands alone.
        assert_eq!(run(&events), vec![(H, 0, 60)]);
    }

    #[test]
    fn gap_of_exactly_the_window_counts() {
        let events = [ev(EditorActivity, 0), ev(EditorActivity, 300)];
        assert_eq!(run(&events), vec![(H, 0, 300)]);
    }

    #[test]
    fn two_sessions_separated_by_idle_gap() {
        let events = [
            ev(EditorActivity, 0),
            ev(EditorActivity, 120),
            ev(EditorActivity, 3_000),
            ev(EditorActivity, 3_090),
        ];
        assert_eq!(run(&events), vec![(H, 0, 120), (H, 3_000, 3_090)]);
    }

    #[test]
    fn overlapping_windows_merge_and_ai_fills_the_remainder() {
        // Signals at 0 and 100 -> W = [0, 400], H = [0, 100]. Agent runs 0..1000.
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(EditorActivity, 100),
            ev(ToolUsed, 600),
            ev(AgentRunFinished, 1_000),
        ];
        let out = run(&events);
        assert_eq!(out, vec![(H, 0, 100), (Ai, 100, 400)]);
        assert_eq!(total(&out, H) + total(&out, Ai), 400);
    }

    #[test]
    fn agent_running_after_window_closes_earns_nothing_more() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 1_200),
        ];
        assert_eq!(run(&events), vec![(Ai, 0, 300)]);
    }

    #[test]
    fn checkin_answer_reopens_the_window_mid_run() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(CheckinAnswered, 250),
            ev(ToolUsed, 600),
            ev(AgentRunFinished, 1_200),
        ];
        // H = [0,250], W = [0,550] -> AI = [250,550]
        assert_eq!(run(&events), vec![(H, 0, 250), (Ai, 250, 550)]);
    }

    #[test]
    fn late_checkin_after_a_dead_zone_opens_a_second_window() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(CheckinAnswered, 250),
            ev(ToolUsed, 600),
            ev(CheckinAnswered, 800),
            ev(AgentRunFinished, 1_200),
        ];
        // 250 -> 800 gap is 550s: no human time between. W = [0,550] U [800,1100].
        assert_eq!(
            run(&events),
            vec![(H, 0, 250), (Ai, 250, 550), (Ai, 800, 1_100)]
        );
    }

    #[test]
    fn agent_activity_with_no_human_signal_earns_nothing() {
        let events = [
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 10),
            ev(ToolUsed, 20),
            ev(AgentRunFinished, 500),
        ];
        assert!(run(&events).is_empty());
    }

    #[test]
    fn unfinished_run_ends_at_last_activity_plus_window() {
        // No Stop event. Last tool at 200 -> run closes at 500. The editor signal at 250
        // extends W to 550, so the run is the limiting factor. H = [0,250].
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 100),
            ev(ToolUsed, 200),
            ev(EditorActivity, 250),
        ];
        assert_eq!(run(&events), vec![(H, 0, 250), (Ai, 250, 500)]);
    }

    #[test]
    fn unfinished_run_is_bounded_by_now() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 100),
        ];
        let out = run_with(&events, &cfg(), 150);
        assert_eq!(out, vec![(Ai, 0, 150)]);
    }

    #[test]
    fn a_stop_after_the_computer_slept_does_not_count_the_night() {
        // Started at 0, last tool at 100, then the computer slept; Claude Code's `Stop`
        // arrives 15 hours later when it wakes up.
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 100),
            ev(AgentRunFinished, 100 + 15 * 3600),
        ];
        // The run ends at its last activity + the idle timeout, like an unfinished one.
        assert_eq!(unattended(&events), [(300, 400)]);
    }

    #[test]
    fn a_run_that_wakes_up_mid_task_resumes_after_the_pause() {
        let wake = 4 * 3600;
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 100),
            // Asleep. On waking the agent carries on with its task, then sleeps again.
            ev(ToolUsed, wake),
            ev(ToolUsed, wake + 10),
            ev(AgentRunFinished, wake + 11 * 3600),
        ];
        assert_eq!(
            unattended(&events),
            [(300, 400), (wake, wake + 10 + RUN_IDLE_TIMEOUT_SECS)]
        );
    }

    #[test]
    fn a_short_silence_inside_a_run_still_counts() {
        // A slow build or a long answer: no tool call for a while, but under the pause.
        let quiet = RUN_PAUSE_SECS;
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 100),
            ev(ToolUsed, 100 + quiet),
            ev(AgentRunFinished, 100 + 2 * quiet),
        ];
        assert_eq!(unattended(&events), [(300, 100 + 2 * quiet)]);
    }

    #[test]
    fn next_prompt_closes_a_dangling_run() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 100),
            // user interrupted: no Stop. New prompt at 200.
            ev(PromptSubmitted, 200),
            ev(AgentRunStarted, 200),
            ev(AgentRunFinished, 260),
        ];
        // H = [0,200]. Run 1 = [0,200] fully human-covered. Run 2 = [200,260] is AI.
        assert_eq!(run(&events), vec![(H, 0, 200), (Ai, 200, 260)]);
    }

    fn interrupted(secs: i64) -> Event {
        let mut e = ev(AgentRunFinished, secs);
        e.meta.interrupts = Some(1);
        e
    }

    #[test]
    fn an_interrupt_ends_the_run_where_you_pressed_esc() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 30),
            interrupted(50),
            ev(PromptSubmitted, 400),
            ev(AgentRunStarted, 400),
            ev(AgentRunFinished, 460),
        ];
        // Run 1 is over at 50, not at the next prompt: nothing of it is left unattended.
        assert_eq!(run(&events), vec![(H, 0, 50), (Ai, 400, 460)]);
        assert!(unattended(&events).is_empty());
        // Without it, the run lasted until 5 minutes after its last tool call, outliving
        // the window.
        let mut dangling = events.to_vec();
        dangling.remove(3);
        assert_eq!(unattended(&dangling), [(300, 330)]);
    }

    #[test]
    fn stopping_the_agent_confirms_the_watching_before_it() {
        // Hands off after the prompt; the window closes at 90 and you press Esc at 100.
        let watched = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            interrupted(100),
        ];
        assert_eq!(run_confirmed(&watched), vec![(Ai, 0, 90)]);
        assert_eq!(unattended_confirmed(&watched), [(90, 100)]);
        // A run that finished on its own at 100 proves nothing about you.
        let mut finished = watched.to_vec();
        finished[2].meta.interrupts = None;
        assert!(run_confirmed(&finished).is_empty());
    }

    #[test]
    fn input_order_does_not_matter() {
        let events = vec![
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(EditorActivity, 100),
            ev(AgentRunFinished, 1_000),
        ];
        let mut shuffled = events.clone();
        shuffled.reverse();
        shuffled.swap(0, 2);
        assert_eq!(run(&events), run(&shuffled));
    }

    #[test]
    fn duplicate_timestamps_do_not_create_empty_intervals() {
        let events = [
            ev(EditorActivity, 10),
            ev(EditorActivity, 10),
            ev(EditorActivity, 70),
            ev(EditorActivity, 70),
        ];
        assert_eq!(run(&events), vec![(H, 10, 70)]);
    }

    #[test]
    fn same_timestamp_start_then_prompt_still_opens_a_run() {
        // PromptSubmitted and AgentRunStarted share a timestamp (how the daemon emits them).
        let events = [
            ev(AgentRunStarted, 5),
            ev(PromptSubmitted, 5),
            ev(AgentRunFinished, 65),
        ];
        assert_eq!(run(&events), vec![(Ai, 5, 65)]);
    }

    #[test]
    fn human_time_is_attributed_to_the_later_signal_project() {
        let events = [
            evp(EditorActivity, 0, "a"),
            evp(EditorActivity, 60, "a"),
            evp(EditorActivity, 120, "b"),
        ];
        let out = credit(&events, &cfg(), ts(FAR));
        let got: Vec<_> = out
            .iter()
            .map(|i| (i.project.clone(), i.start.timestamp(), i.end.timestamp()))
            .collect();
        assert_eq!(
            got,
            vec![(Some("a".into()), 0, 60), (Some("b".into()), 60, 120)]
        );
    }

    #[test]
    fn ai_time_uses_the_run_project() {
        let events = [
            evp(PromptSubmitted, 0, "proj"),
            evp(AgentRunStarted, 0, "proj"),
            evp(AgentRunFinished, 100, "proj"),
        ];
        let out = credit(&events, &cfg(), ts(FAR));
        assert_eq!(out.len(), 1);
        assert_eq!(out[0].project.as_deref(), Some("proj"));
        assert_eq!(out[0].kind, Ai);
    }

    #[test]
    fn concurrent_sessions_never_double_count() {
        let events = [
            evs(PromptSubmitted, 0, "s1"),
            evs(AgentRunStarted, 0, "s1"),
            evs(AgentRunStarted, 0, "s2"),
            evs(AgentRunFinished, 600, "s1"),
            evs(AgentRunFinished, 600, "s2"),
        ];
        assert_eq!(run(&events), vec![(Ai, 0, 300)]);
    }

    #[test]
    fn human_time_is_never_also_counted_as_ai() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(EditorActivity, 60),
            ev(EditorActivity, 120),
            ev(AgentRunFinished, 200),
        ];
        assert_eq!(run(&events), vec![(H, 0, 120), (Ai, 120, 200)]);
    }

    #[test]
    fn custom_window_length_is_respected() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(ToolUsed, 700),
            ev(ToolUsed, 1_400),
            ev(AgentRunFinished, 2_000),
        ];
        let out = run_with(
            &events,
            &AttentionConfig::with_seconds(600)
                .without_confirmation()
                .without_contribution()
                .without_prompt_input(),
            FAR,
        );
        assert_eq!(out, vec![(Ai, 0, 600)]);
    }

    #[test]
    fn default_window_is_35_seconds() {
        assert_eq!(AttentionConfig::default().window, Duration::seconds(35));
        assert_eq!(
            AttentionConfig::with_seconds(0).window,
            Duration::seconds(1)
        );
    }

    // --- confirming you were watching ----------------------------------------------------

    /// Confirmation on, with a 90s window so the timings below read easily.
    fn ninety() -> AttentionConfig {
        AttentionConfig::with_seconds(90).without_prompt_input()
    }
    fn run_confirmed(events: &[Event]) -> Vec<(CreditKind, i64, i64)> {
        run_with(events, &ninety(), FAR)
    }
    fn unattended_confirmed(events: &[Event]) -> Vec<(i64, i64)> {
        unattended_runs(events, &ninety(), ts(FAR))
            .into_iter()
            .map(|r| (r.start.timestamp(), r.end.timestamp()))
            .collect()
    }

    #[test]
    fn confirmation_is_on_by_default() {
        assert_eq!(
            AttentionConfig::default().confirm_within,
            Some(Duration::seconds(20))
        );
    }

    #[test]
    fn reacting_soon_after_a_quiet_stretch_confirms_watching() {
        // Hands off after the prompt; the window closes at 90 and you react at 100.
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 95),
            ev(PromptSubmitted, 100),
        ];
        assert_eq!(run_confirmed(&events), vec![(Ai, 0, 90)]);
        assert_eq!(unattended_confirmed(&events), [(90, 95)]);
    }

    #[test]
    fn reacting_within_the_window_is_hands_on_anyway() {
        // A gap of 90s or less is Hands-on, so there is no Watching to confirm.
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 60),
            ev(PromptSubmitted, 80),
        ];
        assert_eq!(run_confirmed(&events), vec![(H, 0, 80)]);
    }

    #[test]
    fn coming_back_late_means_you_were_not_watching() {
        // On your phone: the agent finished at 60, you came back at 300.
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 60),
            ev(PromptSubmitted, 300),
        ];
        assert!(run_confirmed(&events).is_empty());
        assert_eq!(unattended_confirmed(&events), [(0, 60)]);
    }

    #[test]
    fn exactly_twenty_seconds_still_confirms() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 100),
            ev(UserActive, 110), // window closed at 90
        ];
        assert_eq!(run_confirmed(&events), vec![(Ai, 0, 90)]);
    }

    #[test]
    fn twenty_one_seconds_is_too_late() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 100),
            ev(UserActive, 111),
        ];
        assert!(run_confirmed(&events).is_empty());
    }

    #[test]
    fn no_reaction_at_all_is_unattended() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 60),
        ];
        assert!(run_confirmed(&events).is_empty());
        assert_eq!(unattended_confirmed(&events), [(0, 60)]);
    }

    #[test]
    fn scrolling_the_output_of_a_long_run_confirms_it() {
        // The window runs out at 90 while the agent is still going; a scroll at 100 is
        // within 20s of that, so 0..90 counts. 90..100 is outside the window either way.
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 100),
            ev(AgentRunFinished, 150),
            ev(PromptSubmitted, 160),
        ];
        assert_eq!(run_confirmed(&events), vec![(Ai, 0, 90), (H, 100, 160)]);
        assert_eq!(unattended_confirmed(&events), [(90, 100)]);
    }

    #[test]
    fn hands_on_time_needs_no_confirmation() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 40),
            ev(AgentRunFinished, 60),
        ];
        // 0..40 is Hands-on; 40..60 was hands off and nothing followed it.
        assert_eq!(run_confirmed(&events), vec![(H, 0, 40)]);
        assert_eq!(unattended_confirmed(&events), [(40, 60)]);
    }

    #[test]
    fn a_stretch_split_across_two_agents_is_judged_as_a_whole() {
        // s1 finishes at 40 and s2 carries on to 80; you react at 95. The 0..40 piece is
        // more than 20s before 95, but it belongs to the same hands-off stretch.
        let events = [
            evs(PromptSubmitted, 0, "s1"),
            evs(AgentRunStarted, 0, "s1"),
            evs(AgentRunStarted, 0, "s2"),
            evs(AgentRunFinished, 40, "s1"),
            evs(AgentRunFinished, 80, "s2"),
            evs(PromptSubmitted, 95, "s2"),
        ];
        assert_eq!(total(&run_confirmed(&events), Ai), 80);
    }

    #[test]
    fn only_the_unconfirmed_stretch_is_dropped() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 100), // 10s after the first window closed: confirms 0..90
            // ...then you pick up your phone. The window closes at 190, next input at 400.
            ev(UserActive, 400),
            ev(AgentRunFinished, 420),
            ev(PromptSubmitted, 430),
        ];
        assert_eq!(run_confirmed(&events), vec![(Ai, 0, 90), (H, 400, 430)]);
        // 90..100 was outside the window, 100..190 unconfirmed, 190..400 outside again.
        assert_eq!(unattended_confirmed(&events), [(90, 400)]);
    }

    #[test]
    fn watching_still_waiting_for_confirmation_is_not_counted_yet() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 100),
        ];
        // At 100 you still have until 110 to react: not counted yet.
        assert!(run_with(&events, &ninety(), 100).is_empty());
        // Once the reaction arrives, it is.
        let mut later = events.to_vec();
        later.push(ev(UserActive, 104));
        assert_eq!(run_with(&later, &ninety(), 130), vec![(Ai, 0, 90)]);
    }

    #[test]
    fn confirmed_watching_hands_on_and_unattended_cover_the_run() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 100),
            ev(UserActive, 400),
            ev(ToolUsed, 600),
            ev(AgentRunFinished, 1_000),
        ];
        let out = run_confirmed(&events);
        let away: i64 = unattended_confirmed(&events)
            .iter()
            .map(|(s, e)| e - s)
            .sum();
        assert_eq!(total(&out, H) + total(&out, Ai) + away, 1_000);
    }

    #[test]
    fn with_the_default_window_a_quiet_minute_and_a_half_ends_credit() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 60),
            ev(UserActive, 200), // 140s of silence: not counted as human time
            ev(AgentRunFinished, 1_000),
        ];
        let out = run_with(&events, &ninety().without_confirmation(), FAR);
        // H = [0,60]; W = [0,150] U [200,290].
        assert_eq!(out, vec![(H, 0, 60), (Ai, 60, 150), (Ai, 200, 290)]);
    }

    // --- focus -----------------------------------------------------------------------

    #[test]
    fn losing_focus_closes_the_window_immediately() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 30),
            ev(FocusLost, 40),
            ev(ToolUsed, 600),
            ev(AgentRunFinished, 1_000),
        ];
        // W = [0,40] instead of [0,330].
        assert_eq!(run(&events), vec![(H, 0, 30), (Ai, 30, 40)]);
        assert_eq!(unattended(&events), [(40, 1_000)]);
    }

    #[test]
    fn human_time_does_not_bridge_a_focus_loss() {
        // Away in another app between 50 and 100: the gap is short, but you weren't here.
        let events = [
            ev(UserActive, 0),
            ev(UserActive, 30),
            ev(FocusLost, 50),
            ev(UserActive, 100),
            ev(UserActive, 130),
        ];
        assert_eq!(run(&events), vec![(H, 0, 30), (H, 100, 130)]);
    }

    #[test]
    fn coming_back_reopens_the_window() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(FocusLost, 10),
            ev(UserActive, 500),
            ev(AgentRunFinished, 600),
        ];
        assert_eq!(run(&events), vec![(Ai, 0, 10), (Ai, 500, 600)]);
    }

    #[test]
    fn a_quick_look_at_another_app_is_not_leaving() {
        // Checked the browser from 25 to 35 and carried on typing.
        let events = [
            ev(UserActive, 0),
            ev(UserActive, 20),
            ev(FocusLost, 25),
            ev(UserActive, 35),
            ev(UserActive, 50),
        ];
        assert_eq!(run(&events), vec![(H, 0, 50)]);
    }

    #[test]
    fn a_quick_look_away_keeps_watching_the_agent() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 30),
            ev(FocusLost, 40),
            ev(UserActive, 50),
            ev(ToolUsed, 600),
            ev(AgentRunFinished, 1_000),
        ];
        // Unlike `losing_focus_closes_the_window_immediately`, W stays [0,350].
        assert_eq!(run(&events), vec![(H, 0, 30), (Ai, 30, 350)]);
        assert_eq!(unattended(&events), [(350, 1_000)]);
    }

    #[test]
    fn a_glance_is_fifteen_seconds_at_most() {
        let away = |back: i64| [ev(UserActive, 0), ev(FocusLost, 10), ev(UserActive, back)];
        assert_eq!(run(&away(10 + GLANCE_SECS)), vec![(H, 0, 25)]);
        assert!(run(&away(10 + GLANCE_SECS + 1)).is_empty());
    }

    #[test]
    fn a_glance_needs_you_back_on_the_same_device() {
        // Input on the laptop at 15 doesn't bring you back to the PC, which you left at 10
        // until 30: 0..15 isn't counted, only the laptop-to-PC stretch after it.
        let events = [
            (PC, ev(UserActive, 0)),
            (PC, ev(FocusLost, 10)),
            (LAPTOP, ev(UserActive, 15)),
            (PC, ev(UserActive, 30)),
        ];
        assert_eq!(run_devices(&events), vec![(H, 15, 30)]);
    }

    // --- several devices ----------------------------------------------------------------

    const PC: Device = 1;
    const LAPTOP: Device = 2;

    fn run_devices(events: &[(Device, Event)]) -> Vec<(CreditKind, i64, i64)> {
        let tagged: Vec<(Device, &Event)> = events.iter().map(|(d, e)| (*d, e)).collect();
        breakdown_devices(&tagged, &cfg(), ts(FAR))
            .0
            .iter()
            .map(|i| (i.kind, i.start.timestamp(), i.end.timestamp()))
            .collect()
    }

    #[test]
    fn switching_apps_on_the_laptop_does_not_cut_off_the_pc() {
        let events = [
            (PC, ev(UserActive, 0)),
            (LAPTOP, ev(FocusLost, 15)),
            (PC, ev(UserActive, 30)),
            (PC, ev(UserActive, 60)),
        ];
        assert_eq!(run_devices(&events), vec![(H, 0, 60)]);
    }

    #[test]
    fn laptop_activity_in_between_does_not_split_a_stretch_at_the_pc() {
        // PC input at 110 and 150. Meanwhile the laptop has input, loses focus, has input.
        let events = [
            (PC, ev(UserActive, 110)),
            (LAPTOP, ev(UserActive, 120)),
            (LAPTOP, ev(FocusLost, 130)),
            (LAPTOP, ev(UserActive, 140)),
            (PC, ev(UserActive, 150)),
        ];
        assert_eq!(run_devices(&events), vec![(H, 110, 150)]);
    }

    #[test]
    fn switching_apps_on_the_device_you_use_still_closes_the_window() {
        // Away for 19s: longer than a glance.
        let events = [
            (PC, ev(UserActive, 0)),
            (PC, ev(FocusLost, 15)),
            (PC, ev(UserActive, 34)),
        ];
        assert!(run_devices(&events).is_empty());
    }

    #[test]
    fn input_on_either_device_counts_once() {
        // Active on both at once: 0..60 of wall clock, not 120.
        let events = [
            (PC, ev(UserActive, 0)),
            (LAPTOP, ev(UserActive, 10)),
            (PC, ev(UserActive, 30)),
            (LAPTOP, ev(UserActive, 60)),
        ];
        assert_eq!(run_devices(&events), vec![(H, 0, 60)]);
    }

    #[test]
    fn a_focus_loss_on_one_device_only_closes_that_devices_window() {
        // Prompt on the laptop, then leave it at 40 while still typing on the PC at 20.
        let events = [
            (LAPTOP, ev(PromptSubmitted, 0)),
            (LAPTOP, ev(AgentRunStarted, 0)),
            (PC, ev(UserActive, 20)),
            (LAPTOP, ev(FocusLost, 40)),
            (LAPTOP, ev(ToolUsed, 600)),
            (LAPTOP, ev(AgentRunFinished, 1_000)),
        ];
        // Hands-on 0..20; the PC input at 20 keeps its own window open to 320.
        assert_eq!(run_devices(&events), vec![(H, 0, 20), (Ai, 20, 320)]);
    }

    #[test]
    fn one_device_matches_the_untagged_functions() {
        let events = vec![
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(UserActive, 30),
            ev(FocusLost, 40),
            ev(UserActive, 500),
            ev(AgentRunFinished, 600),
        ];
        let tagged: Vec<(Device, Event)> = events.iter().cloned().map(|e| (PC, e)).collect();
        assert_eq!(run_devices(&tagged), run(&events));
    }

    #[test]
    fn focus_loss_is_not_a_human_signal() {
        assert!(!FocusLost.is_human_signal());
        assert!(run(&[ev(FocusLost, 0), ev(FocusLost, 10)]).is_empty());
    }

    // --- contribution ------------------------------------------------------------------

    /// A 45s window with a 600s contribution rule, without confirmation.
    fn contrib() -> AttentionConfig {
        AttentionConfig::with_seconds(45)
            .without_confirmation()
            .with_contribution_secs(600)
            .without_prompt_input()
    }

    /// Mouse or keyboard input in the agent app every 30s over `[from, to]`.
    fn presence(from: i64, to: i64) -> Vec<Event> {
        (from..=to).step_by(30).map(|t| ev(UserActive, t)).collect()
    }

    #[test]
    fn presence_alone_stops_earning_after_the_contribution_window() {
        // One prompt, then the agent builds for 50 minutes while you scroll its output:
        // you're watching it, not working, and only for as long as the prompt reaches.
        let mut events = vec![
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 3_000),
        ];
        events.extend((600..3_000).step_by(600).map(|t| ev(ToolUsed, t)));
        events.extend(presence(30, 3_000));
        let out = run_with(&events, &contrib(), FAR);
        assert_eq!(out, vec![(H, 0, 30), (Ai, 30, 600)]);
        let away: Vec<_> = unattended_runs(&events, &contrib(), ts(FAR))
            .into_iter()
            .map(|r| (r.start.timestamp(), r.end.timestamp()))
            .collect();
        assert_eq!(away, [(600, 3_000)]);
    }

    #[test]
    fn a_contribution_counts_the_reading_just_before_it() {
        // 25 minutes of scrolling, then an edit: the 10 minutes before the edit count.
        let mut events = presence(0, 1_500);
        events.push(ev(EditorActivity, 1_500));
        assert_eq!(run_with(&events, &contrib(), FAR), vec![(H, 900, 1_500)]);
    }

    #[test]
    fn answering_byte_mid_run_keeps_the_time_counting() {
        let mut events = vec![
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(CheckinAnswered, 500),
            ev(AgentRunFinished, 1_500),
        ];
        events.extend(presence(30, 1_500));
        // 0..600 from the prompt, extended to 1100 by the answer at 500.
        let out = run_with(&events, &contrib(), FAR);
        assert_eq!(total(&out, H) + total(&out, Ai), 1_100);
        assert_eq!(out.last().map(|&(_, _, e)| e), Some(1_100));
    }

    #[test]
    fn watching_also_needs_a_contribution_nearby() {
        // Prompt, then hands off: Watching runs while the window is open, and the window
        // stays open (by presence every 40s) far longer than the contribution reaches.
        let mut events = vec![
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 2_000),
        ];
        events.extend((40..=2_000).step_by(40).map(|t| ev(UserActive, t)));
        let out = run_with(&events, &contrib(), FAR);
        assert_eq!(total(&out, H) + total(&out, Ai), 600);
        assert!(out.iter().all(|&(_, _, e)| e <= 600), "{out:?}");
    }

    #[test]
    fn a_commit_the_agent_made_is_not_a_contribution() {
        let mut events = presence(0, 1_500);
        events.push(Event::new(ts(1_500), Source::ClaudeCode, Commit));
        assert!(run_with(&events, &contrib(), FAR).is_empty());
        let mine = Event::new(ts(1_500), Source::Git, Commit);
        assert!(mine.is_contribution());
        assert!(!ev(UserActive, 0).is_contribution());
    }

    /// `e` about a text of `len` characters (a prompt, or an answer to Byte).
    fn text(mut e: Event, len: u32) -> Event {
        e.meta.text_len = Some(len);
        e
    }

    fn finished(secs: i64, output_tokens: Option<u64>) -> Event {
        let mut e = ev(AgentRunFinished, secs);
        e.meta.output_tokens = output_tokens;
        e
    }

    #[test]
    fn a_quick_reply_only_reaches_a_minute() {
        // "continue", then 50 minutes of scrolling while the agent builds.
        let mut events = vec![
            text(ev(PromptSubmitted, 0), 8),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 3_000),
        ];
        events.extend(presence(30, 3_000));
        assert_eq!(
            run_with(&events, &contrib(), FAR),
            vec![(H, 0, 30), (Ai, 30, 60)]
        );
        // A prompt with something in it reaches the whole window after it.
        events[0] = text(ev(PromptSubmitted, 0), 40);
        let out = run_with(&events, &contrib(), FAR);
        assert_eq!(total(&out, H) + total(&out, Ai), 600);
    }

    #[test]
    fn a_quick_reply_only_counts_a_minute_of_reading_before_it() {
        let mut events = presence(0, 1_500);
        events.push(text(ev(PromptSubmitted, 1_500), 2));
        assert_eq!(run_with(&events, &contrib(), FAR), vec![(H, 1_440, 1_500)]);
    }

    #[test]
    fn a_short_answer_to_byte_is_a_quick_reply_but_a_snapshot_is_not() {
        let checkin = |kind: CheckinKind, len: Option<u32>| {
            let mut e = Event::new(ts(1_500), Source::Desktop, CheckinAnswered);
            e.meta.checkin_kind = Some(kind);
            e.meta.text_len = len;
            e
        };
        let full = Duration::seconds(600);
        let reach = |e: &Event| contribution_reach(e, full).map(|d| d.num_seconds());
        assert_eq!(reach(&checkin(CheckinKind::Question, Some(3))), Some(60));
        assert_eq!(reach(&checkin(CheckinKind::Note, Some(30))), Some(600));
        assert_eq!(reach(&checkin(CheckinKind::Snapshot, Some(0))), Some(600));
        // Only the text in the answer counts, even without a length.
        let mut e = checkin(CheckinKind::Question, None);
        e.meta.checkin_text = Some("  idk  ".into());
        assert_eq!(reach(&e), Some(60));
    }

    #[test]
    fn contribution_reach_by_kind() {
        let full = Duration::seconds(600);
        let reach = |e: &Event| contribution_reach(e, full).map(|d| d.num_seconds());
        // A prompt of unknown length gets the benefit of the doubt.
        assert_eq!(reach(&ev(PromptSubmitted, 0)), Some(600));
        assert_eq!(reach(&text(ev(PromptSubmitted, 0), 19)), Some(60));
        assert_eq!(reach(&text(ev(PromptSubmitted, 0), 20)), Some(600));
        // Mostly pasted: only the typed part counts.
        let mut pasted = text(ev(PromptSubmitted, 0), 400);
        pasted.meta.typed_permille = Some(25);
        assert_eq!(reach(&pasted), Some(60));
        // An edit is judged by what was typed, when it says; presence is no contribution.
        assert_eq!(reach(&text(ev(EditorActivity, 0), 1)), Some(600));
        let mut typed = text(ev(EditorActivity, 0), 400);
        typed.meta.typed_permille = Some(40);
        assert_eq!(reach(&typed), Some(60));
        typed.meta.typed_permille = Some(50);
        assert_eq!(reach(&typed), Some(600));
        assert_eq!(reach(&ev(UserActive, 0)), None);
        // Stopping the agent is one key: a quick reply. A run that just ends is no
        // contribution at all, and neither is a tool call that failed.
        assert_eq!(reach(&interrupted(0)), Some(60));
        assert_eq!(reach(&ev(AgentRunFinished, 0)), None);
        let mut failed = ev(ToolUsed, 0);
        failed.meta.tool_failed = Some(true);
        assert_eq!(reach(&failed), None);
        // A window shorter than a quick reply's reach caps it.
        let short = Duration::seconds(30);
        let quick = text(ev(PromptSubmitted, 0), 2);
        assert_eq!(contribution_reach(&quick, short), Some(short));
    }

    #[test]
    fn a_prompt_reaches_back_as_long_as_writing_it_takes() {
        let full = Duration::seconds(300);
        let span = |e: &Event, repeat| {
            contribution_span(e, full, repeat).map(|(b, a)| (b.num_seconds(), a.num_seconds()))
        };
        // 40 characters take seconds to write: a minute back, the whole window ahead.
        assert_eq!(
            span(&text(ev(PromptSubmitted, 0), 40), false),
            Some((60, 300))
        );
        assert_eq!(
            span(&text(ev(PromptSubmitted, 0), 600), false),
            Some((200, 300))
        );
        assert_eq!(
            span(&text(ev(PromptSubmitted, 0), 5_000), false),
            Some((300, 300))
        );
        // Unknown length: the benefit of the doubt.
        assert_eq!(span(&ev(PromptSubmitted, 0), false), Some((300, 300)));
        // Edits and reviews reach the whole window both ways, as before.
        assert_eq!(span(&ev(EditorActivity, 0), false), Some((300, 300)));
        assert_eq!(span(&ev(DiffReviewed, 0), false), Some((300, 300)));
        // A quick reply or a repeated prompt: a minute either side.
        assert_eq!(
            span(&text(ev(PromptSubmitted, 0), 8), false),
            Some((60, 60))
        );
        assert_eq!(
            span(&text(ev(PromptSubmitted, 0), 600), true),
            Some((60, 60))
        );
        assert_eq!(span(&ev(UserActive, 0), false), None);
    }

    #[test]
    fn a_prompt_sent_again_within_the_hour_is_a_repeat() {
        let hashed = |secs, hash: &str| {
            let mut e = text(ev(PromptSubmitted, secs), 100);
            e.meta.content_hash = Some(hash.to_string());
            e
        };
        let events = [
            hashed(0, "a"),
            hashed(600, "a"),
            hashed(700, "b"),
            hashed(600 + REPEAT_PROMPT_SECS + 1, "a"),
        ];
        let repeats = Repeats::new(&events);
        let flags: Vec<bool> = events.iter().map(|e| repeats.is_repeat(e)).collect();
        assert_eq!(flags, [false, true, false, false]);
        assert!(!repeats.is_repeat(&ev(EditorActivity, 600)));
    }

    #[test]
    fn a_repeated_prompt_only_reaches_a_minute() {
        let hashed = |secs| {
            let mut e = text(ev(PromptSubmitted, secs), 100);
            e.meta.content_hash = Some("same".to_string());
            e
        };
        let mut events = vec![hashed(0), hashed(2_000)];
        events.extend(presence(1_200, 2_400));
        let out = run_with(&events, &contrib(), FAR);
        assert_eq!(out, vec![(H, 1_940, 2_060)]);
    }

    #[test]
    fn reading_time_follows_the_reply_and_the_changes() {
        let full = Duration::seconds(300);
        let mut e = finished(0, Some(100_000));
        e.meta.reply_len = Some(1_500);
        // 1500 characters at 15 a second, 60 changed lines at 2 a second; the tokens (which
        // count hidden thinking and the code the tools wrote) no longer matter.
        assert_eq!(
            reading_time(&e, full, 60).map(|d| d.num_seconds()),
            Some(130)
        );
        e.meta.reply_len = Some(0);
        assert_eq!(
            reading_time(&e, full, 0).map(|d| d.num_seconds()),
            Some(MIN_READ_SECS)
        );
        assert_eq!(
            reading_time(&e, full, 10_000).map(|d| d.num_seconds()),
            Some(300)
        );
    }

    #[test]
    fn a_runs_changes_add_to_its_reading_time() {
        // 400 lines changed in this session's run (and 1000 in another session's, which
        // don't count): 200s of reading after it finishes.
        let mut fin = finished(100, None);
        fin.meta.reply_len = Some(0);
        let mut mine = evs(ToolUsed, 50, "s");
        mine.meta.lines_added = Some(300);
        mine.meta.lines_removed = Some(100);
        let mut theirs = evs(ToolUsed, 60, "other");
        theirs.meta.lines_added = Some(1_000);
        let mut events = vec![
            evs(AgentRunStarted, 0, "s"),
            evs(AgentRunStarted, 55, "other"),
            mine,
            theirs,
            evs(AgentRunFinished, 61, "other"),
            fin.with_session("s"),
        ];
        events.extend(presence(700, 1_000));
        events.push(text(ev(PromptSubmitted, 0), 8));
        let out = run_with(&events, &contrib(), FAR);
        let reading: Vec<_> = out.into_iter().filter(|&(_, s, _)| s >= 100).collect();
        assert!(reading.is_empty(), "{reading:?}");
        // With you there right after it finishes, the 200s count.
        events.extend(presence(100, 400));
        let out = run_with(&events, &contrib(), FAR);
        let reading: Vec<_> = out.into_iter().filter(|&(_, s, _)| s >= 100).collect();
        assert_eq!(reading, vec![(H, 100, 300)]);
    }

    #[test]
    fn input_while_the_agent_works_is_watching_but_writing_the_next_prompt_is_hands_on() {
        // The agent works from 0 to 1200 (a tool call every minute) while you move the
        // mouse; at 600 you send a 300 character prompt, which took 100s to write.
        let mut events = vec![text(ev(PromptSubmitted, 0), 900), ev(AgentRunStarted, 0)];
        events.extend((60..1_200).step_by(60).map(|t| ev(ToolUsed, t)));
        events.push(ev(AgentRunFinished, 1_200));
        events.push(text(ev(PromptSubmitted, 600), 300));
        events.extend(presence(30, 1_170));
        let out = run_with(&events, &contrib(), FAR);
        let hands_on: Vec<_> = out.iter().filter(|&&(k, _, _)| k == H).collect();
        assert_eq!(hands_on, vec![&(H, 0, 30), &(H, 500, 600)]);
        // Watching runs on to the end of the run, within the window after your last input.
        assert_eq!(total(&out, H) + total(&out, Ai), 1_200);
    }

    #[test]
    fn watching_with_input_inside_it_is_confirmed_by_each_input() {
        // The real rules: confirmation on. A prompt, then mouse input every 15s while the
        // agent works, until you switch apps at 200. Every piece is confirmed by the input
        // that ends it; only the last stretch (after 195) waits for one that never comes.
        let cfg = AttentionConfig::with_seconds(35);
        let mut events = vec![text(ev(PromptSubmitted, 0), 40), ev(AgentRunStarted, 0)];
        events.extend((30..600).step_by(30).map(|t| ev(ToolUsed, t)));
        events.push(ev(AgentRunFinished, 600));
        events.extend((15..=195).step_by(15).map(|t| ev(UserActive, t)));
        events.push(ev(FocusLost, 200));
        let out = run_with(&events, &cfg, FAR);
        assert_eq!(out, vec![(H, 0, 15), (Ai, 15, 195)]);
    }

    // --- prompts need someone at the keyboard -------------------------------------------

    /// The real rules, without confirmation so the timings below read easily.
    fn typed_rules() -> AttentionConfig {
        AttentionConfig::with_seconds(35).without_confirmation()
    }

    fn breakdown_tagged(
        events: &[(Device, Event)],
        cfg: &AttentionConfig,
    ) -> Vec<(CreditKind, i64, i64)> {
        let tagged: Vec<(Device, &Event)> = events.iter().map(|(d, e)| (*d, e)).collect();
        breakdown_devices(&tagged, cfg, ts(FAR))
            .0
            .iter()
            .map(|i| (i.kind, i.start.timestamp(), i.end.timestamp()))
            .collect()
    }

    #[test]
    fn prompts_nobody_typed_earn_nothing() {
        // A script types a different 40 character prompt into the agent's session every
        // 30s for ten minutes, and nobody touches the computer.
        let mut events = vec![ev(AgentRunFinished, 600)];
        for (i, t) in (0..600).step_by(30).enumerate() {
            let mut prompt = text(ev(PromptSubmitted, t), 40);
            prompt.meta.content_hash = Some(format!("prompt {i}"));
            events.extend([prompt, ev(AgentRunStarted, t), ev(ToolUsed, t + 15)]);
        }
        let real = AttentionConfig::with_seconds(35);
        assert!(run_with(&events, &real, FAR).is_empty());
        let away: i64 = unattended_runs(&events, &real, ts(FAR))
            .iter()
            .map(|r| (r.end - r.start).num_seconds())
            .sum();
        assert_eq!(away, 600);
        // Without the check, the same events earn the whole run up to the last prompt
        // (the 30s after it are Watching that nothing confirms).
        let unchecked = run_with(&events, &real.without_prompt_input(), FAR);
        assert_eq!(total(&unchecked, H) + total(&unchecked, Ai), 570);
    }

    #[test]
    fn a_prompt_counts_with_input_up_to_25_seconds_either_side() {
        let prompt = || text(ev(PromptSubmitted, 1_000), 40);
        let with_input = |at: i64| run_with(&[ev(UserActive, at), prompt()], &typed_rules(), FAR);
        // Input before the prompt: the gap to it is Hands-on.
        assert_eq!(with_input(1_000 - PROMPT_INPUT_SECS), vec![(H, 975, 1_000)]);
        assert!(with_input(1_000 - PROMPT_INPUT_SECS - 1).is_empty());
        // Input after it (presence writes the key that sent it a little later).
        assert_eq!(
            with_input(1_000 + PROMPT_INPUT_SECS),
            vec![(H, 1_000, 1_000 + PROMPT_INPUT_SECS)]
        );
        assert!(with_input(1_000 + PROMPT_INPUT_SECS + 1).is_empty());
    }

    #[test]
    fn input_on_another_computer_vouches_for_a_prompt() {
        // The agent runs on the PC and you drive it from the laptop (SSH, T3 Code): the
        // prompt is recorded on the PC, the typing on the laptop.
        let mut events = vec![
            (PC, text(ev(PromptSubmitted, 1_000), 40)),
            (LAPTOP, ev(UserActive, 1_010)),
        ];
        assert_eq!(
            breakdown_tagged(&events, &typed_rules()),
            vec![(H, 1_000, 1_010)]
        );
        // Input on the prompt's own computer still counts as before.
        events.push((PC, ev(UserActive, 990)));
        assert_eq!(
            breakdown_tagged(&events, &typed_rules()),
            vec![(H, 990, 1_010)]
        );
    }

    #[test]
    fn a_remote_prompt_still_needs_input_within_25_seconds() {
        let at = |laptop: i64| {
            let events = [
                (PC, text(ev(PromptSubmitted, 1_000), 40)),
                (LAPTOP, ev(UserActive, laptop)),
            ];
            breakdown_tagged(&events, &typed_rules())
        };
        assert!(!at(1_000 + PROMPT_INPUT_SECS).is_empty());
        assert!(at(1_000 + PROMPT_INPUT_SECS + 1).is_empty());
        assert!(at(1_000 - PROMPT_INPUT_SECS - 1).is_empty());
    }

    #[test]
    fn a_remote_prompt_belongs_to_the_computer_it_was_typed_on() {
        // Typed on the laptop for the PC, then you leave the app on the laptop. The window
        // the prompt opened closes there, as it would for a prompt typed on the laptop.
        let events = [
            (LAPTOP, ev(UserActive, 990)),
            (PC, text(ev(PromptSubmitted, 1_000), 40)),
            (LAPTOP, ev(FocusLost, 1_010)),
            (LAPTOP, ev(UserActive, 1_030)),
        ];
        assert_eq!(
            breakdown_tagged(&events, &typed_rules()),
            vec![(H, 990, 1_000)]
        );
        // Leaving an app on the PC, where nobody is, doesn't close it.
        let events = [
            (LAPTOP, ev(UserActive, 990)),
            (PC, text(ev(PromptSubmitted, 1_000), 40)),
            (PC, ev(FocusLost, 1_010)),
            (LAPTOP, ev(UserActive, 1_030)),
        ];
        assert_eq!(
            breakdown_tagged(&events, &typed_rules()),
            vec![(H, 990, 1_030)]
        );
    }

    #[test]
    fn only_prompts_need_input_near_them() {
        // Edits, reviews and commits come from tools that see the person act.
        let events = [ev(EditorActivity, 0), ev(DiffReviewed, 20)];
        assert_eq!(run_with(&events, &typed_rules(), FAR), vec![(H, 0, 20)]);
    }

    #[test]
    fn reading_time_follows_the_output() {
        let full = Duration::seconds(600);
        let read = |e: &Event| reading_time(e, full, 0).map(|d| d.num_seconds());
        assert_eq!(read(&finished(0, Some(800))), Some(200));
        assert_eq!(read(&finished(0, Some(10))), Some(MIN_READ_SECS));
        assert_eq!(read(&finished(0, None)), Some(MIN_READ_SECS));
        assert_eq!(read(&finished(0, Some(u64::MAX))), Some(600));
        assert_eq!(read(&ev(PromptSubmitted, 0)), None);
        // The configured window caps even the minimum.
        let tiny = Duration::seconds(10);
        assert_eq!(reading_time(&finished(0, None), tiny, 0), Some(tiny));
    }

    #[test]
    fn reading_a_finished_result_counts_for_as_long_as_it_takes_to_read() {
        // Prompt, a 1000s run with 800 output tokens (200s of reading), then scrolling on.
        let mut events = vec![
            text(ev(PromptSubmitted, 0), 40),
            ev(AgentRunStarted, 0),
            finished(1_000, Some(800)),
        ];
        events.extend(presence(30, 2_000));
        let after_run = |events: &[Event]| -> Vec<_> {
            let out = run_with(events, &contrib(), FAR);
            out.into_iter().filter(|&(_, s, _)| s >= 1_000).collect()
        };
        assert_eq!(after_run(&events), vec![(H, 1_000, 1_200)]);
        // A two-line answer leaves only the minimum to read.
        events[2] = finished(1_000, Some(20));
        assert_eq!(after_run(&events), vec![(H, 1_000, 1_000 + MIN_READ_SECS)]);
    }

    #[test]
    fn a_contribution_on_another_device_counts() {
        // Reading on the PC from 0 to 600, then a prompt from the laptop at 1000: the PC
        // time within 600s of it (400..600) counts.
        let mut events: Vec<(Device, Event)> =
            presence(0, 600).into_iter().map(|e| (PC, e)).collect();
        events.push((LAPTOP, ev(PromptSubmitted, 1_000)));
        let tagged: Vec<(Device, &Event)> = events.iter().map(|(d, e)| (*d, e)).collect();
        let out: Vec<_> = breakdown_devices(&tagged, &contrib(), ts(FAR))
            .0
            .iter()
            .map(|i| (i.kind, i.start.timestamp(), i.end.timestamp()))
            .collect();
        assert_eq!(out, vec![(H, 400, 600)]);
    }

    #[test]
    fn the_contribution_rule_can_be_turned_off() {
        let events = presence(0, 3_000);
        let off = contrib().with_contribution_secs(0);
        assert_eq!(off.contribution_within, None);
        assert_eq!(run_with(&events, &off, FAR), vec![(H, 0, 3_000)]);
        assert!(run_with(&events, &contrib(), FAR).is_empty());
    }

    // --- one agent at a time -----------------------------------------------------------

    #[test]
    fn the_overlap_goes_to_the_most_recently_prompted_session() {
        let events = [
            evp(PromptSubmitted, 0, "a").with_session("s1"),
            evp(AgentRunStarted, 0, "a").with_session("s1"),
            evp(PromptSubmitted, 100, "b").with_session("s2"),
            evp(AgentRunStarted, 100, "b").with_session("s2"),
            evp(AgentRunFinished, 250, "a").with_session("s1"),
            evp(AgentRunFinished, 250, "b").with_session("s2"),
        ];
        let out = credit(&events, &cfg(), ts(FAR));
        let got: Vec<_> = out
            .iter()
            .map(|i| {
                (
                    i.kind,
                    i.project.as_deref(),
                    i.start.timestamp(),
                    i.end.timestamp(),
                )
            })
            .collect();
        // Human 0..100 (the two prompts), then s2 was prompted last, so 100..250 is s2's.
        assert_eq!(got, vec![(H, Some("b"), 0, 100), (Ai, Some("b"), 100, 250)]);

        // s1 kept running from 100 to 250 while you watched s2. You were there, so it isn't
        // unattended, even though the time went to s2.
        assert!(unattended_runs(&events, &cfg(), ts(FAR)).is_empty());
    }

    #[test]
    fn when_the_watched_agent_finishes_the_other_one_takes_over() {
        let events = [
            evs(PromptSubmitted, 0, "s1"),
            evs(AgentRunStarted, 0, "s1"),
            evs(PromptSubmitted, 10, "s2"),
            evs(AgentRunStarted, 10, "s2"),
            evs(AgentRunFinished, 100, "s2"),
            evs(UserActive, 150, "s1"),
            evs(AgentRunFinished, 200, "s1"),
        ];
        // H = [0,10] U [10,150]; s2 owns 10..100, then only s1 is left (100..200).
        let out = run(&events);
        assert_eq!(out, vec![(H, 0, 150), (Ai, 150, 200)]);
        // s1's 10..100 overlapped s2, which you were watching: you were there for both.
        assert!(unattended(&events).is_empty());
    }

    #[test]
    fn two_agents_never_add_up_to_more_than_the_clock() {
        let mut events = vec![
            evs(PromptSubmitted, 0, "s1"),
            evs(AgentRunStarted, 0, "s1"),
            evs(PromptSubmitted, 5, "s2"),
            evs(AgentRunStarted, 5, "s2"),
            evs(AgentRunFinished, 600, "s1"),
            evs(AgentRunFinished, 600, "s2"),
        ];
        events.extend((30..=600).step_by(30).map(|t| ev(UserActive, t)));
        let counted: i64 = run(&events).iter().map(|(_, s, e)| e - s).sum();
        assert_eq!(counted, 600);
        // Switching between the two the whole time: neither was unattended.
        assert!(unattended(&events).is_empty());
    }

    #[test]
    fn an_agent_left_running_after_you_go_is_still_unattended() {
        // Two agents; you watch until 100 and leave. Both keep going until 600.
        let events = [
            evs(PromptSubmitted, 0, "s1"),
            evs(AgentRunStarted, 0, "s1"),
            evs(PromptSubmitted, 5, "s2"),
            evs(AgentRunStarted, 5, "s2"),
            evs(UserActive, 100, "s2"),
            evs(FocusLost, 110, "s2"),
            evs(AgentRunFinished, 600, "s1"),
            evs(AgentRunFinished, 600, "s2"),
        ];
        // Counted 0..110; both runs are unattended from there.
        assert_eq!(unattended(&events), [(110, 600), (110, 600)]);
    }

    #[test]
    fn buckets_split_at_minute_boundaries() {
        let intervals = vec![CreditedInterval {
            start: ts(30),
            end: ts(150),
            project: Some("p".into()),
            kind: H,
        }];
        let b = minute_buckets(&intervals, &[], &[]);
        let got: Vec<_> = b.iter().map(|b| (b.minute, b.human_s, b.ai_s)).collect();
        assert_eq!(got, vec![(0, 30, 0), (60, 60, 0), (120, 30, 0)]);
    }

    #[test]
    fn buckets_never_exceed_sixty_seconds_per_project() {
        let intervals = vec![
            CreditedInterval {
                start: ts(0),
                end: ts(30),
                project: None,
                kind: H,
            },
            CreditedInterval {
                start: ts(30),
                end: ts(60),
                project: None,
                kind: Ai,
            },
        ];
        let b = minute_buckets(&intervals, &[], &[]);
        assert_eq!(b.len(), 1);
        assert!(b[0].human_s + b[0].ai_s <= 60);
        assert_eq!((b[0].human_s, b[0].ai_s), (30, 30));
    }

    #[test]
    fn empty_buckets_are_dropped() {
        // 300 ms of credit rounds to 0 seconds: nothing to sync.
        let iv = CreditedInterval {
            start: ts(0),
            end: ts(0) + Duration::milliseconds(300),
            project: None,
            kind: Ai,
        };
        assert!(minute_buckets(&[iv], &[], &[]).is_empty());
    }

    #[test]
    fn buckets_union_unattended_time_from_parallel_agents() {
        let run = |s, e| UnattendedRun {
            start: ts(s),
            end: ts(e),
            project: Some("p".into()),
        };
        // Two agents overlap from 30 to 60; the union is 50s, split across two minutes.
        let b = minute_buckets(&[], &[run(10, 60), run(30, 70)], &[]);
        let got: Vec<_> = b.iter().map(|b| (b.minute, b.unattended_s)).collect();
        assert_eq!(got, vec![(0, 50), (60, 10)]);
        assert!(b.iter().all(|b| b.human_s == 0 && b.ai_s == 0));
    }

    #[test]
    fn buckets_count_checkins() {
        let events = [
            ev(CheckinAnswered, 10),
            ev(CheckinAnswered, 20),
            ev(CheckinAnswered, 70),
        ];
        let b = build_buckets(&events, &cfg(), ts(FAR));
        let got: Vec<_> = b.iter().map(|b| (b.minute, b.checkins)).collect();
        assert_eq!(got, vec![(0, 2), (60, 1)]);
    }

    #[test]
    fn end_to_end_buckets() {
        let events = [
            ev(PromptSubmitted, 0),
            ev(AgentRunStarted, 0),
            ev(AgentRunFinished, 90),
        ];
        let b = build_buckets(&events, &cfg(), ts(FAR));
        let ai: u32 = b.iter().map(|b| b.ai_s).sum();
        assert_eq!(ai, 90);
    }

    #[test]
    fn helper_set_operations() {
        assert_eq!(
            merge(vec![(5, 10), (0, 3), (3, 4), (9, 12)]),
            vec![(0, 4), (5, 12)]
        );
        assert_eq!(
            intersect(&[(0, 10), (20, 30)], &[(5, 25)]),
            vec![(5, 10), (20, 25)]
        );
        assert_eq!(
            subtract(&[(0, 10)], &[(2, 4), (6, 7)]),
            vec![(0, 2), (4, 6), (7, 10)]
        );
        assert_eq!(subtract(&[(0, 10)], &[(0, 10)]), Vec::<Span>::new());
    }
}
