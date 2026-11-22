//! When should Byte (the desktop mascot) ask a question, and what?
//!
//! Byte only speaks while an agent is running and you haven't *contributed* for a while: no
//! prompt, edit, review or answer, only scrolling or nothing at all. Time only counts near a
//! contribution (see `hindsight_core::attention`), so Byte asks shortly before that runs
//! out: answering is a contribution, which is the whole point. Someone following the agent
//! can say what it's doing; someone who isn't, can't. It never speaks while snoozed and asks
//! at most once per quiet stretch. A quick reply ("continue") only keeps time counting for a
//! minute, so Byte asks soon after one.
//!
//! Byte's cadence is deliberately separate from the (much shorter) attention window, so it
//! doesn't pop up every time you glance away from the agent.

use chrono::{DateTime, Duration, Utc};
use hindsight_core::attention::contribution_reach;
use hindsight_core::{Event, EventKind};

/// How long Byte waits after your last contribution when the server's rules don't limit
/// time to contributions. Byte asks shortly before it ends.
pub fn ask_window() -> Duration {
    Duration::minutes(5)
}

/// Everything the decision depends on, gathered by the caller.
#[derive(Debug, Clone)]
pub struct Context {
    pub now: DateTime<Utc>,
    pub credit: Option<Credit>,
    pub run_active: bool,
    pub snoozed_until: Option<DateTime<Utc>>,
    pub last_asked: Option<DateTime<Utc>>,
}

/// An agent run is considered active when its latest activity is newer than the latest
/// `AgentRunFinished` and recent enough that it can still be credited.
pub fn run_active(events: &[Event], now: DateTime<Utc>, window: Duration) -> bool {
    let latest =
        |pred: fn(EventKind) -> bool| events.iter().filter(|e| pred(e.kind)).map(|e| e.ts).max();
    let activity = latest(|k| matches!(k, EventKind::AgentRunStarted | EventKind::ToolUsed));
    let finished = latest(|k| k == EventKind::AgentRunFinished);
    match activity {
        Some(a) => finished.is_none_or(|f| a > f) && now - a <= window * 2,
        None => false,
    }
}

/// How long your contributions keep time counting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Credit {
    /// When you last did something to the work. Byte asks at most once after each.
    pub last: DateTime<Utc>,
    /// When time stops counting: the end of the contribution that reaches furthest.
    pub until: DateTime<Utc>,
    /// How far that contribution reaches.
    pub reach: Duration,
}

/// Your credit from `events`, contributions reaching at most `window` (see
/// [`contribution_reach`]). Scrolling or moving the mouse doesn't count.
pub fn credit(events: &[Event], window: Duration) -> Option<Credit> {
    let mut out: Option<Credit> = None;
    for e in events {
        let Some(reach) = contribution_reach(e, window) else {
            continue;
        };
        let until = e.ts + reach;
        let c = out.get_or_insert(Credit {
            last: e.ts,
            until,
            reach,
        });
        c.last = c.last.max(e.ts);
        if until > c.until {
            c.until = until;
            c.reach = reach;
        }
    }
    out
}

/// Ask when time has 2 minutes (or half its reach, if less) left but hasn't stopped
/// counting yet.
pub fn should_ask(ctx: &Context) -> bool {
    if ctx.snoozed_until.is_some_and(|s| s > ctx.now) || !ctx.run_active {
        return false;
    }
    let Some(c) = ctx.credit else {
        return false;
    };
    let left = c.until - ctx.now;
    let lead = Duration::minutes(2).min(c.reach / 2);
    if left <= Duration::zero() || left > lead {
        return false;
    }
    // At most one question per contribution.
    ctx.last_asked.is_none_or(|asked| asked < c.last)
}

/// What the agent has mostly been doing since your last contribution, from its tool names
/// alone (never their input). Byte asks about that, so the question fits the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Activity {
    /// Writing or changing files.
    Editing,
    /// Running commands: builds, tests, scripts.
    Running,
    /// Reading, searching the code or the web.
    Exploring,
    /// Handing work to a subagent.
    Delegating,
    /// Nothing to go on (no tool calls yet, or tools Byte doesn't know).
    Working,
}

impl Activity {
    /// Claude Code's and OpenCode's tool names (OpenCode spells them in lower case).
    fn of_tool(name: &str) -> Option<Activity> {
        Some(match name.to_ascii_lowercase().as_str() {
            "edit" | "multiedit" | "write" | "patch" | "notebookedit" => Activity::Editing,
            "bash" | "shell" => Activity::Running,
            "read" | "grep" | "glob" | "list" | "ls" | "webfetch" | "websearch" => {
                Activity::Exploring
            }
            "task" | "agent" => Activity::Delegating,
            _ => return None,
        })
    }
}

/// The kind of tool the agent used most since `since` (ties go to the one used last).
pub fn activity(events: &[Event], since: Option<DateTime<Utc>>) -> Activity {
    let mut seen: Vec<(Activity, usize, DateTime<Utc>)> = Vec::new();
    let tools = events
        .iter()
        .filter(|e| e.kind == EventKind::ToolUsed && since.is_none_or(|s| e.ts >= s));
    for e in tools {
        let Some(a) = e.meta.tool_name.as_deref().and_then(Activity::of_tool) else {
            continue;
        };
        match seen.iter_mut().find(|(k, _, _)| *k == a) {
            Some((_, n, last)) => {
                *n += 1;
                *last = (*last).max(e.ts);
            }
            None => seen.push((a, 1, e.ts)),
        }
    }
    seen.into_iter()
        .max_by_key(|&(_, n, last)| (n, last))
        .map_or(Activity::Working, |(a, _, _)| a)
}

// Byte's questions, by what the agent is doing: `(text, mood)`. What makes a good one:
// * Only someone following along can answer it. It asks about the last few minutes, not
//   the session: "what are you hoping to ship?" can be answered from memory.
// * Open, never yes/no. "No" is a quick reply that only keeps time counting for a minute,
//   so Byte would be back 30 seconds later. Each asks what, which or why.
// * One sentence, nothing to look up. You already know it if you were watching.
// * Worth reading later. Answers go into your history, so they should describe the work.
// * Fits the bubble: two lines, at most `MAX_QUESTION_CHARS`.
const EDITING: &[(&str, &str)] = &[
    ("Which code is the agent changing, and why?", "nerd"),
    ("What should this change fix or add once it's done?", "nerd"),
    ("What will you check first in the agent's edit?", "wave"),
];
const RUNNING: &[(&str, &str)] = &[
    ("What is the agent running, and what do you expect?", "nerd"),
    ("What would tell you this run worked?", "wave"),
    ("If this fails, what's your best guess why?", "dumb"),
];
const EXPLORING: &[(&str, &str)] = &[
    ("What is the agent looking for?", "dumb"),
    ("What question is the agent trying to answer?", "nerd"),
    ("What has the agent found so far?", "happy"),
];
const DELEGATING: &[(&str, &str)] = &[
    ("What did the agent hand off to a helper?", "nerd"),
    ("What is the side task the agent just started for?", "dumb"),
];
const WORKING: &[(&str, &str)] = &[
    ("What is the agent working on right now?", "nerd"),
    ("What is the agent's next step, as you see it?", "wave"),
    ("What's the trickiest part of what it's doing?", "happy"),
    ("What will you check when the agent is done?", "wave"),
];

fn questions(a: Activity) -> &'static [(&'static str, &'static str)] {
    match a {
        Activity::Editing => EDITING,
        Activity::Running => RUNNING,
        Activity::Exploring => EXPLORING,
        Activity::Delegating => DELEGATING,
        Activity::Working => WORKING,
    }
}

/// Pick a question about `activity`, round-robin by a persisted counter that goes up by one
/// per question, so Byte never asks the same thing twice in a row: `(text, mood)`.
pub fn pick_question(counter: u64, activity: Activity) -> (&'static str, &'static str) {
    let qs = questions(activity);
    qs[(counter % qs.len() as u64) as usize]
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;
    use hindsight_core::Source;

    fn ts(secs: i64) -> DateTime<Utc> {
        Utc.timestamp_opt(secs, 0).unwrap()
    }
    fn ev(kind: EventKind, secs: i64) -> Event {
        Event::new(ts(secs), Source::ClaudeCode, kind)
    }
    /// A contribution at `last` reaching the full 5 minutes.
    fn full(last: i64) -> Credit {
        Credit {
            last: ts(last),
            until: ts(last + 300),
            reach: Duration::minutes(5),
        }
    }
    fn ctx(now: i64, last_contribution: Option<i64>) -> Context {
        Context {
            now: ts(now),
            credit: last_contribution.map(full),
            run_active: true,
            snoozed_until: None,
            last_asked: None,
        }
    }

    #[test]
    fn asks_when_window_is_about_to_lapse() {
        assert!(!should_ask(&ctx(100, Some(0)))); // plenty of time left
        assert!(should_ask(&ctx(200, Some(0)))); // 3:20 in, 5:00 window -> 2 min lead = 3:00
        assert!(should_ask(&ctx(299, Some(0))));
        assert!(!should_ask(&ctx(300, Some(0)))); // window already closed
    }

    #[test]
    fn never_asks_without_a_run_or_a_human_signal() {
        let mut c = ctx(250, Some(0));
        c.run_active = false;
        assert!(!should_ask(&c));
        assert!(!should_ask(&ctx(250, None)));
    }

    #[test]
    fn respects_snooze() {
        let mut c = ctx(250, Some(0));
        c.snoozed_until = Some(ts(1000));
        assert!(!should_ask(&c));
        c.snoozed_until = Some(ts(100)); // already expired
        assert!(should_ask(&c));
    }

    #[test]
    fn asks_at_most_once_per_window() {
        let mut c = ctx(250, Some(0));
        c.last_asked = Some(ts(200));
        assert!(!should_ask(&c));
        // A new contribution at t=240 starts a new window; asking at 450 is allowed again.
        c.credit = Some(full(240));
        c.now = ts(450);
        assert!(should_ask(&c));
    }

    #[test]
    fn run_activity_detection() {
        let w = Duration::minutes(5);
        assert!(!run_active(&[], ts(10), w));
        let started = [ev(EventKind::AgentRunStarted, 0)];
        assert!(run_active(&started, ts(100), w));
        let finished = [
            ev(EventKind::AgentRunStarted, 0),
            ev(EventKind::AgentRunFinished, 50),
        ];
        assert!(!run_active(&finished, ts(100), w));
        let restarted = [
            ev(EventKind::AgentRunStarted, 0),
            ev(EventKind::AgentRunFinished, 50),
            ev(EventKind::ToolUsed, 60),
        ];
        assert!(run_active(&restarted, ts(100), w));
        // Stale: dangling run with no activity for > 2 windows.
        assert!(!run_active(&started, ts(100_000), w));
    }

    #[test]
    fn credit_ignores_agent_events_and_mere_presence() {
        let events = [
            ev(EventKind::PromptSubmitted, 5),
            ev(EventKind::ToolUsed, 99),
            ev(EventKind::UserActive, 120),
        ];
        assert_eq!(credit(&events, Duration::minutes(5)), Some(full(5)));
        assert_eq!(credit(&events[1..], Duration::minutes(5)), None);
    }

    fn prompt(secs: i64, len: u32) -> Event {
        let mut e = ev(EventKind::PromptSubmitted, secs);
        e.meta.text_len = Some(len);
        e
    }

    #[test]
    fn asks_soon_after_a_quick_reply() {
        // "continue" at 0 keeps time counting for a minute: Byte asks in its last 30s.
        let c = credit(&[prompt(0, 8)], Duration::minutes(5));
        let at = |now: i64| {
            should_ask(&Context {
                now: ts(now),
                credit: c,
                ..ctx(0, None)
            })
        };
        assert!(!at(20));
        assert!(at(30));
        assert!(at(59));
        assert!(!at(60));
    }

    #[test]
    fn a_quick_reply_does_not_cut_a_real_prompt_short() {
        // A real prompt at 0 still counts until 300 after "ok" at 100; Byte asks before
        // that, once, as the "ok" is the latest contribution.
        let c = credit(&[prompt(0, 60), prompt(100, 2)], Duration::minutes(5)).unwrap();
        assert_eq!((c.last, c.until), (ts(100), ts(300)));
        let mut cx = Context {
            now: ts(200),
            credit: Some(c),
            ..ctx(0, None)
        };
        assert!(should_ask(&cx));
        cx.last_asked = Some(ts(190));
        assert!(!should_ask(&cx));
    }

    const ALL: [Activity; 5] = [
        Activity::Editing,
        Activity::Running,
        Activity::Exploring,
        Activity::Delegating,
        Activity::Working,
    ];

    #[test]
    fn questions_cycle_without_repeating() {
        for a in ALL {
            let n = questions(a).len() as u64;
            assert!(n >= 2, "{a:?} needs two questions to avoid repeats");
            assert_eq!(pick_question(0, a), pick_question(n, a));
            for c in 0..n {
                assert_ne!(pick_question(c, a).0, pick_question(c + 1, a).0);
            }
        }
    }

    /// Longest question, in characters: two lines of the bubble.
    const MAX_QUESTION_CHARS: usize = 60;

    #[test]
    fn questions_are_open_and_fit_the_bubble() {
        let open = ["What", "Which", "Why", "How", "Where", "If"];
        for a in ALL {
            for &(text, mood) in questions(a) {
                assert!(
                    text.chars().count() <= MAX_QUESTION_CHARS,
                    "too long: {text}"
                );
                assert!(text.ends_with('?'), "not a question: {text}");
                let first = text.split([' ', '\'']).next().unwrap();
                assert!(open.contains(&first), "not open-ended: {text}");
                assert!(["wave", "happy", "nerd", "dumb"].contains(&mood));
            }
        }
    }

    fn tool(name: &str, secs: i64) -> Event {
        let mut e = ev(EventKind::ToolUsed, secs);
        e.meta.tool_name = Some(name.into());
        e
    }

    #[test]
    fn activity_is_the_most_used_kind_of_tool() {
        let events = [
            tool("Read", 1),
            tool("Edit", 2),
            tool("MultiEdit", 3),
            tool("Bash", 4),
        ];
        assert_eq!(activity(&events, None), Activity::Editing);
        // OpenCode's lower-case names count the same.
        assert_eq!(activity(&[tool("bash", 1)], None), Activity::Running);
        assert_eq!(activity(&[tool("Task", 1)], None), Activity::Delegating);
    }

    #[test]
    fn activity_ties_go_to_the_latest_and_only_count_since_you_contributed() {
        let events = [tool("Grep", 1), tool("Bash", 2)];
        assert_eq!(activity(&events, None), Activity::Running);
        let events = [tool("Edit", 1), tool("Edit", 2), tool("Grep", 10)];
        assert_eq!(activity(&events, Some(ts(5))), Activity::Exploring);
    }

    #[test]
    fn activity_without_known_tools_is_working() {
        assert_eq!(activity(&[], None), Activity::Working);
        let events = [tool("TodoWrite", 1), ev(EventKind::PromptSubmitted, 2)];
        assert_eq!(activity(&events, None), Activity::Working);
    }
}
