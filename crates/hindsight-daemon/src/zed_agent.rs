//! Zed's own agent: the one built into Zed's agent panel.
//!
//! It has no hooks to call `emit`, but Zed saves each of its threads to
//! `threads/threads.db` in Zed's data directory every time a message is added: your prompt
//! as soon as you send it, and each reply of the agent once the tools it called have run.
//! So while the daemon runs it looks at that file every [`POLL_SECS`] seconds (a `stat`,
//! nothing more while the file doesn't change), reads the threads that changed, and turns
//! what's new into the events the Claude Code hooks produce, through [`hook::map_hook`]:
//!
//! * a message you sent: `PromptSubmitted` and `AgentRunStarted`;
//! * each tool call: `ToolUsed`, with lines added and removed for `edit_file` and
//!   `write_file`, and the hashes of the lines it wrote, to see later how many you kept;
//! * a reply that calls no tools, which ends the turn: `AgentRunFinished`, with the tokens
//!   the thread used since the last one and the model.
//!
//! A thread the agent started itself (its `spawn_agent` tool) is the agent's work: its
//! messages start runs but are never your prompts.
//!
//! Times are when the daemon noticed, at most a few seconds late. What happened while the
//! daemon wasn't running isn't recorded: threads are read in full when it starts, and only
//! what they get after that counts.
//!
//! Agents from elsewhere that Zed runs in the same panel (Claude Code, Codex, Gemini and
//! others, over ACP) keep their threads to themselves and aren't in this file.
//!
//! **Privacy:** as with the hooks, a prompt is read for its length and a keyed hash, a tool
//! call for its name, line counts and a keyed hash of the file's path. Nothing from the
//! thread is stored, and the file is only ever opened read-only.

use std::collections::{HashMap, HashSet};
use std::io::Read;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

use anyhow::{anyhow, bail, Result};
use chrono::{DateTime, Utc};
use hindsight_core::pricing::Tokens;
use hindsight_core::privacy::Hasher;
use hindsight_core::{EventKind, Source};
use rusqlite::{Connection, OpenFlags, OptionalExtension};
use serde_json::Value;

use crate::db::Db;
use crate::hook::{self, HookInput};

/// How often the threads file is looked at.
pub const POLL_SECS: u64 = 3;
/// Threads saved within this long of the daemon starting are read then, so what they get
/// next can be told apart from what they had. Older ones are read when they next change.
const BASELINE_DAYS: i64 = 30;
/// A thread bigger than this (decompressed) is not read.
const MAX_THREAD_BYTES: u64 = 256 * 1024 * 1024;

/// The threads files of every Zed installed (native and Flatpak).
pub fn threads_dbs() -> Vec<PathBuf> {
    let Some(home) = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf()) else {
        return Vec::new();
    };
    crate::connect::zed_data_dirs(&home)
        .into_iter()
        .map(|d| d.join("threads").join("threads.db"))
        .collect()
}

pub async fn run_loop(db: Db) {
    let mut watchers: Vec<Watcher> = threads_dbs().into_iter().map(Watcher::new).collect();
    let mut tick = tokio::time::interval(Duration::from_secs(POLL_SECS));
    tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        tick.tick().await;
        if !watchers.iter().any(Watcher::changed) {
            continue;
        }
        // Reading a thread means decompressing and parsing it: off the async thread.
        let db = db.clone();
        let polled = tokio::task::spawn_blocking(move || {
            for w in &mut watchers {
                if let Err(e) = w.poll(&db, Utc::now()) {
                    tracing::debug!(path = %w.path.display(), "reading Zed's agent threads: {e:#}");
                }
            }
            watchers
        })
        .await;
        match polled {
            Ok(w) => watchers = w,
            Err(_) => return,
        }
    }
}

/// `hindsight-daemon zed-agent`: print what would be recorded from Zed's agent, live, and
/// record nothing.
pub async fn check() -> Result<()> {
    let db = Db::open_in_memory()?;
    let mut watchers: Vec<Watcher> = threads_dbs()
        .into_iter()
        .map(|p| Watcher {
            dry_run: true,
            ..Watcher::new(p)
        })
        .collect();
    for w in &watchers {
        let state = if w.path.exists() {
            ""
        } else {
            " (not there yet)"
        };
        println!("Reading {}{state}", w.path.display());
    }
    println!("Use Zed's agent; what it does shows here. Nothing is recorded. Ctrl+C stops.");
    let mut tick = tokio::time::interval(Duration::from_secs(1));
    loop {
        tick.tick().await;
        for w in &mut watchers {
            let before = Utc::now() - chrono::Duration::milliseconds(1);
            if let Err(e) = w.poll(&db, Utc::now()) {
                println!("can't read {}: {e:#}", w.path.display());
            }
            for e in db.events_since(before)? {
                let m = &e.meta;
                let mut line = format!("{}  {:?}", e.ts.format("%H:%M:%S"), e.kind);
                let mut add = |label: &str, v: Option<String>| {
                    if let Some(v) = v {
                        line.push_str(&format!("  {label} {v}"));
                    }
                };
                add("project", e.project.clone());
                add("chars", m.text_len.map(|n| n.to_string()));
                add("tool", m.tool_name.clone());
                add("language", m.language.clone());
                add("+lines", m.lines_added.map(|n| n.to_string()));
                add("-lines", m.lines_removed.map(|n| n.to_string()));
                add("model", m.model.clone());
                add("output tokens", m.output_tokens.map(|n| n.to_string()));
                add("input tokens", m.input_tokens.map(|n| n.to_string()));
                println!("{line}");
            }
        }
    }
}

// ---- one thread ---------------------------------------------------------------------------

/// What a thread holds, as far as Hindsight cares.
#[derive(Debug, Default)]
struct Snapshot {
    items: Vec<Item>,
    model: Option<String>,
    /// Everything the thread has used so far.
    tokens: Tokens,
}

#[derive(Debug)]
enum Item {
    Prompt {
        id: String,
        text: String,
    },
    Tool {
        id: String,
        name: String,
        input: Value,
    },
    /// A reply of the agent, after its tool calls. One that called none ends the turn.
    Reply {
        ends_turn: bool,
    },
}

impl Item {
    fn key(&self) -> Option<&str> {
        match self {
            Item::Prompt { id, .. } | Item::Tool { id, .. } => Some(id),
            Item::Reply { .. } => None,
        }
    }
}

impl Snapshot {
    /// Whether the agent is at work: the thread doesn't end on a reply that ends the turn.
    fn running(&self) -> bool {
        !matches!(
            self.items.last(),
            None | Some(Item::Reply { ends_turn: true })
        )
    }
}

/// Read a saved thread (`DbThread` in Zed's `crates/agent/src/db.rs`). Its messages are
/// `{"User": {"id", "content": [{"Text": ..}, {"Mention": ..}]}}` and
/// `{"Agent": {"content": [{"Text": ..}, {"ToolUse": {"id", "name", "input"}}]}}`.
fn snapshot(thread: &Value) -> Snapshot {
    fn list(v: Option<&Value>) -> impl Iterator<Item = &Value> {
        v.and_then(Value::as_array).into_iter().flatten()
    }
    let mut items = Vec::new();
    for m in list(thread.get("messages")) {
        if let Some(user) = m.get("User") {
            let Some(id) = user.get("id").and_then(Value::as_str) else {
                continue;
            };
            // What you wrote. Files you mentioned are attached apart from it.
            let text = list(user.get("content"))
                .filter_map(|c| c.get("Text").and_then(Value::as_str))
                .collect::<Vec<_>>()
                .join("\n");
            items.push(Item::Prompt {
                id: id.to_string(),
                text,
            });
        } else if let Some(agent) = m.get("Agent") {
            let mut tools = 0;
            for c in list(agent.get("content")) {
                let Some(t) = c.get("ToolUse") else {
                    continue;
                };
                let field = |k: &str| t.get(k).and_then(Value::as_str).map(str::to_string);
                let (Some(id), Some(name)) = (field("id"), field("name")) else {
                    continue;
                };
                // TODO: failed tool calls. The message's `tool_results` should hold each
                // call's result with an `is_error` flag (unverified against a real thread),
                // but a call is recorded as soon as it is saved, often before its result is.
                // Telling failures apart means holding a call back until its result is
                // saved, then sending `PostToolUseFailure` for one with `is_error`.
                items.push(Item::Tool {
                    id,
                    name,
                    input: tool_input(t),
                });
                tools += 1;
            }
            items.push(Item::Reply {
                ends_turn: tools == 0,
            });
        }
    }
    let usage = thread.get("cumulative_token_usage");
    let num = |k: &str| {
        usage
            .and_then(|u| u.get(k))
            .and_then(Value::as_u64)
            .unwrap_or(0)
    };
    Snapshot {
        items,
        model: thread
            .pointer("/model/model")
            .and_then(Value::as_str)
            .map(str::to_string),
        tokens: Tokens {
            input: num("input_tokens"),
            output: num("output_tokens"),
            cache_read: num("cache_read_input_tokens"),
            cache_write: num("cache_creation_input_tokens"),
        },
    }
}

/// A tool call's input: saved as `{"type": "json", "value": ...}`, or by older Zeds as the
/// value itself.
fn tool_input(tool_use: &Value) -> Value {
    match tool_use.get("input") {
        Some(Value::Object(o)) if o.len() == 2 && o.contains_key("type") => {
            o.get("value").cloned().unwrap_or(Value::Null)
        }
        Some(v) => v.clone(),
        None => Value::Null,
    }
}

/// What has been recorded of one thread.
#[derive(Debug, Default)]
struct Seen {
    /// Prompts and tool calls recorded, or already there when the daemon first read it.
    keys: HashSet<String>,
    running: bool,
    /// The thread's tokens when its last run was recorded as finished.
    tokens: Tokens,
}

impl Seen {
    /// Everything in `snap` taken as already recorded.
    fn baseline(snap: &Snapshot) -> Seen {
        Seen {
            keys: snap
                .items
                .iter()
                .filter_map(Item::key)
                .map(str::to_string)
                .collect(),
            running: snap.running(),
            tokens: snap.tokens,
        }
    }
}

/// Something that happened in a thread, in the order it did.
#[derive(Debug, PartialEq)]
enum Step {
    Prompt(String),
    /// A run nobody prompted: the agent carried on (Zed's "continue", a retry).
    Start,
    Tool(String, Value),
    /// The run ended, having used these tokens.
    Finish(Tokens),
}

fn minus(a: Tokens, b: Tokens) -> Tokens {
    Tokens {
        input: a.input.saturating_sub(b.input),
        output: a.output.saturating_sub(b.output),
        cache_read: a.cache_read.saturating_sub(b.cache_read),
        cache_write: a.cache_write.saturating_sub(b.cache_write),
    }
}

/// What's new in `snap` since `seen`, updating `seen`. Prompts and tool calls are told apart
/// by id, so a thread you rewound (editing an earlier message) records only what's new.
fn steps(seen: &mut Seen, snap: &Snapshot) -> Vec<Step> {
    let mut out = Vec::new();
    let finish = |seen: &mut Seen, out: &mut Vec<Step>| {
        out.push(Step::Finish(minus(snap.tokens, seen.tokens)));
        seen.tokens = snap.tokens;
        seen.running = false;
    };
    for item in &snap.items {
        let Some(key) = item.key() else {
            continue;
        };
        if !seen.keys.insert(key.to_string()) {
            continue;
        }
        match item {
            Item::Prompt { text, .. } => {
                // Sent while the agent was still at it, or after you stopped it: that run is over.
                if seen.running {
                    finish(seen, &mut out);
                }
                out.push(Step::Prompt(text.clone()));
                seen.running = true;
            }
            Item::Tool { name, input, .. } => {
                if !seen.running {
                    out.push(Step::Start);
                    seen.running = true;
                }
                out.push(Step::Tool(name.clone(), input.clone()));
            }
            Item::Reply { .. } => {}
        }
    }
    if seen.running && !snap.running() {
        finish(seen, &mut out);
    }
    out
}

/// Zed's tools name a file from its project folder's name (`hindsight/src/main.rs`). The
/// absolute path, as the editor and the other agents report it, so its keyed hash matches.
/// Zed writes `/` on every platform, so the path is rebuilt with the platform's separator.
fn absolute(path: &str, folders: &[PathBuf]) -> Option<PathBuf> {
    let p = Path::new(path);
    if p.is_absolute() {
        return None;
    }
    let first = p.components().next()?.as_os_str();
    folders
        .iter()
        .find(|f| f.file_name() == Some(first))
        .and_then(|f| f.parent())
        .map(|parent| parent.join(p).components().collect())
}

/// A thread's row: everything but its contents.
#[derive(Debug)]
struct Row {
    id: String,
    /// Started by the agent itself (`spawn_agent`).
    subagent: bool,
    /// The project folders it was started in.
    folders: Vec<PathBuf>,
    updated_at: String,
}

/// Record `steps` of one thread as events. Returns how many.
fn record(
    db: &Db,
    hasher: &Hasher,
    row: &Row,
    model: Option<&str>,
    steps: Vec<Step>,
    now: DateTime<Utc>,
    dry_run: bool,
) -> Result<usize> {
    if steps.is_empty() {
        return Ok(0);
    }
    let cwd = row
        .folders
        .first()
        .map(|f| f.to_string_lossy().into_owned());
    let project = cwd.as_deref().and_then(hook::project_from_cwd);
    let mut recorded = 0;
    for step in steps {
        let mut input = HookInput {
            session_id: Some(row.id.clone()),
            cwd: cwd.clone(),
            ..HookInput::default()
        };
        let event = match &step {
            Step::Prompt(text) if !row.subagent => {
                input.prompt = Some(text.clone());
                "UserPromptSubmit"
            }
            Step::Prompt(_) | Step::Start => "AgentRunStart",
            Step::Tool(name, tool_input) => {
                let mut tool_input = tool_input.clone();
                if let Some(abs) = tool_input
                    .get("path")
                    .and_then(Value::as_str)
                    .and_then(|p| absolute(p, &row.folders))
                {
                    tool_input["path"] = Value::String(abs.to_string_lossy().into_owned());
                }
                input.tool_name = Some(name.clone());
                input.tool_input = Some(tool_input);
                "PostToolUse"
            }
            Step::Finish(_) => "Stop",
        };
        input.hook_event_name = Some(event.to_string());
        let mut events = hook::map_hook(&input, Source::zed_agent(), now, hasher);
        if let Step::Finish(tokens) = &step {
            for fin in events
                .iter_mut()
                .filter(|e| e.kind == EventKind::AgentRunFinished)
            {
                crate::attach_usage(fin, tokens, model.map(str::to_string));
            }
        }
        for e in &events {
            db.insert_event(e)?;
        }
        recorded += events.len();
        if let Some(p) = &project {
            let lines = hook::ai_line_hashes(&input, hasher);
            if !lines.is_empty() {
                db.insert_ai_lines(p, &lines, now)?;
            }
        }
    }
    if let (false, Some(p), Some(c)) = (dry_run, &project, &cwd) {
        crate::note_repo(db, p, c)?;
    }
    Ok(recorded)
}

// ---- the threads file ---------------------------------------------------------------------

/// The size and age of the file and its write-ahead log: when neither changed, nothing did.
type Stamp = [(Option<SystemTime>, u64); 2];

fn stamp(path: &Path) -> Option<Stamp> {
    let meta = |p: &Path| {
        std::fs::metadata(p)
            .ok()
            .map(|m| (m.modified().ok(), m.len()))
    };
    let mut wal = path.as_os_str().to_owned();
    wal.push("-wal");
    Some([meta(path)?, meta(Path::new(&wal)).unwrap_or((None, 0))])
}

fn rows(conn: &Connection) -> Result<Vec<Row>> {
    let read = |sql: &str| -> rusqlite::Result<Vec<Row>> {
        let mut stmt = conn.prepare(sql)?;
        let rows = stmt.query_map([], |r| {
            let folders: Option<String> = r.get(2)?;
            Ok(Row {
                id: r.get(0)?,
                subagent: r.get::<_, Option<String>>(1)?.is_some(),
                folders: folders
                    .unwrap_or_default()
                    .lines()
                    .filter(|l| !l.is_empty())
                    .map(PathBuf::from)
                    .collect(),
                updated_at: r.get(3)?,
            })
        })?;
        rows.collect()
    };
    // Zeds from before threads had parents and folders don't have those columns.
    Ok(
        read("SELECT id, parent_id, folder_paths, updated_at FROM threads")
            .or_else(|_| read("SELECT id, NULL, NULL, updated_at FROM threads"))?,
    )
}

fn load(conn: &Connection, id: &str) -> Result<Option<Value>> {
    let Some((data_type, data)) = conn
        .query_row(
            "SELECT data_type, data FROM threads WHERE id = ?1",
            [id],
            |r| Ok((r.get::<_, String>(0)?, r.get::<_, Vec<u8>>(1)?)),
        )
        .optional()?
    else {
        return Ok(None);
    };
    let json = match data_type.as_str() {
        "zstd" => {
            let decoder = ruzstd::decoding::StreamingDecoder::new(data.as_slice())
                .map_err(|e| anyhow!("zstd: {e:?}"))?;
            let mut out = Vec::new();
            decoder.take(MAX_THREAD_BYTES).read_to_end(&mut out)?;
            out
        }
        "json" => data,
        other => bail!("unknown thread data type {other}"),
    };
    Ok(Some(serde_json::from_slice(&json)?))
}

fn recent(updated_at: &str, now: DateTime<Utc>) -> bool {
    DateTime::parse_from_rfc3339(updated_at).map_or(true, |t| {
        now - t.to_utc() < chrono::Duration::days(BASELINE_DAYS)
    })
}

/// One Zed's threads file, and what has been recorded from it.
pub struct Watcher {
    path: PathBuf,
    stamp: Option<Stamp>,
    /// Each thread's `updated_at` when it was last read.
    updated: HashMap<String, String>,
    threads: HashMap<String, Seen>,
    /// Whether the file has been read once: what was in it then is history.
    primed: bool,
    /// Only to show what would be recorded: no commit hooks are added.
    dry_run: bool,
}

impl Watcher {
    pub fn new(path: PathBuf) -> Self {
        Watcher {
            path,
            stamp: None,
            updated: HashMap::new(),
            threads: HashMap::new(),
            primed: false,
            dry_run: false,
        }
    }

    fn changed(&self) -> bool {
        stamp(&self.path).is_some_and(|s| self.stamp != Some(s))
    }

    /// Read the threads that changed and record what's new in them. Returns the number of
    /// events recorded.
    pub fn poll(&mut self, db: &Db, now: DateTime<Utc>) -> Result<usize> {
        let Some(stamp) = stamp(&self.path) else {
            return Ok(0);
        };
        if self.stamp == Some(stamp) {
            return Ok(0);
        }
        let conn = Connection::open_with_flags(
            &self.path,
            OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
        )?;
        conn.busy_timeout(Duration::from_secs(1))?;
        let rows = rows(&conn)?;
        let hasher = db.hasher()?;
        let mut recorded = 0;
        for row in &rows {
            if self.updated.get(&row.id) == Some(&row.updated_at) {
                continue;
            }
            let known = self.updated.contains_key(&row.id);
            if !self.primed && !recent(&row.updated_at, now) {
                // Old history: read only if it's taken up again.
                self.updated.insert(row.id.clone(), row.updated_at.clone());
                continue;
            }
            let thread = match load(&conn, &row.id) {
                Ok(Some(t)) => t,
                Ok(None) => continue,
                Err(e) => {
                    // Try again next time.
                    tracing::debug!("reading a Zed agent thread: {e:#}");
                    continue;
                }
            };
            self.updated.insert(row.id.clone(), row.updated_at.clone());
            let snap = snapshot(&thread);
            let seen = match self.threads.get_mut(&row.id) {
                Some(seen) => seen,
                None if !self.primed => {
                    self.threads.insert(row.id.clone(), Seen::baseline(&snap));
                    continue;
                }
                None => {
                    let mut seen = Seen::default();
                    if known {
                        // An old thread taken up again: only a prompt just sent is new.
                        seen = Seen::baseline(&snap);
                        if let Some(Item::Prompt { id, .. }) = snap.items.last() {
                            seen.keys.remove(id);
                            seen.running = false;
                        }
                    }
                    self.threads.entry(row.id.clone()).or_insert(seen)
                }
            };
            let steps = steps(seen, &snap);
            recorded += record(
                db,
                &hasher,
                row,
                snap.model.as_deref(),
                steps,
                now,
                self.dry_run,
            )?;
        }
        let ids: HashSet<&str> = rows.iter().map(|r| r.id.as_str()).collect();
        self.updated.retain(|id, _| ids.contains(id.as_str()));
        self.threads.retain(|id, _| ids.contains(id.as_str()));
        if !self.primed && !self.dry_run {
            tracing::info!(path = %self.path.display(), "reading Zed's agent threads");
        }
        self.primed = true;
        self.stamp = Some(stamp);
        Ok(recorded)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use hindsight_core::Event;
    use serde_json::json;

    fn user(id: &str, text: &str) -> Value {
        json!({"User": {"id": id, "content": [
            {"Text": text},
            {"Mention": {"uri": {"File": {"abs_path": "/x/secret_mention.rs"}},
                         "content": "fn mentioned_secret() {}"}}
        ]}})
    }

    fn tool(id: &str, name: &str, input: Value) -> Value {
        json!({"Agent": {"content": [
            {"Text": "Let me do that."},
            {"ToolUse": {"id": id, "name": name, "raw_input": input.to_string(),
                         "input": {"type": "json", "value": input},
                         "is_input_complete": true, "thought_signature": null}}
        ], "tool_results": {}, "reasoning_details": null}})
    }

    fn reply(text: &str) -> Value {
        json!({"Agent": {"content": [{"Text": text}], "tool_results": {}}})
    }

    fn thread(messages: &[Value], output_tokens: u64) -> Value {
        json!({
            "title": "Secret title", "messages": messages,
            "updated_at": "2026-11-24T12:00:00Z",
            "cumulative_token_usage": {"input_tokens": 100, "output_tokens": output_tokens,
                                       "cache_read_input_tokens": 1000},
            "request_token_usage": {},
            "model": {"provider": "anthropic", "model": "claude-sonnet-5-5"},
            "version": "0.3.0"
        })
    }

    #[test]
    fn a_thread_reads_as_prompts_tool_calls_and_replies() {
        let edit =
            json!({"path": "proj/src/lib.rs", "edits": [{"old_text": "a", "new_text": "b"}]});
        let snap = snapshot(&thread(
            &[
                user("u1", "fix it"),
                tool("t1", "edit_file", edit.clone()),
                reply("done"),
                json!("Resume"),
            ],
            5,
        ));
        assert!(
            matches!(&snap.items[0], Item::Prompt { id, text } if id == "u1" && text == "fix it")
        );
        assert!(
            matches!(&snap.items[1], Item::Tool { id, name, input } if id == "t1" && name == "edit_file" && *input == edit)
        );
        assert!(matches!(snap.items[2], Item::Reply { ends_turn: false }));
        assert!(matches!(snap.items[3], Item::Reply { ends_turn: true }));
        assert_eq!(snap.items.len(), 4);
        assert!(!snap.running());
        assert_eq!(snap.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!((snap.tokens.output, snap.tokens.cache_read), (5, 1000));
    }

    #[test]
    fn older_tool_inputs_are_the_value_itself() {
        let t = json!({"id": "t", "name": "read_file", "input": {"path": "a/b.rs"}});
        assert_eq!(tool_input(&t), json!({"path": "a/b.rs"}));
    }

    #[test]
    fn steps_follow_a_turn_and_an_interrupted_one() {
        let mut seen = Seen::default();
        let s = snapshot(&thread(&[user("u1", "go")], 0));
        assert_eq!(steps(&mut seen, &s), vec![Step::Prompt("go".into())]);
        assert!(seen.running);

        let s = snapshot(&thread(
            &[
                user("u1", "go"),
                tool("t1", "terminal", json!({"command": "ls"})),
            ],
            7,
        ));
        assert_eq!(
            steps(&mut seen, &s),
            vec![Step::Tool("terminal".into(), json!({"command": "ls"}))]
        );

        // You stopped it and wrote again: the first run is over, with what it used.
        let s = snapshot(&thread(
            &[
                user("u1", "go"),
                tool("t1", "terminal", json!({"command": "ls"})),
                user("u2", "no, stop"),
            ],
            9,
        ));
        let st = steps(&mut seen, &s);
        assert!(matches!(&st[0], Step::Finish(t) if t.output == 9 && t.input == 100));
        assert_eq!(st[1], Step::Prompt("no, stop".into()));

        let s = snapshot(&thread(
            &[
                user("u1", "go"),
                tool("t1", "terminal", json!({"command": "ls"})),
                user("u2", "no, stop"),
                reply("ok"),
            ],
            12,
        ));
        let st = steps(&mut seen, &s);
        assert!(matches!(&st[..], [Step::Finish(t)] if t.output == 3 && t.input == 0));
        // Nothing new: nothing again.
        assert!(steps(&mut seen, &s).is_empty());
    }

    /// A path as this platform writes it.
    fn native(path: &str) -> String {
        if cfg!(windows) {
            path.replace('/', "\\")
        } else {
            path.to_string()
        }
    }

    #[test]
    fn tool_paths_become_absolute_from_the_project_folder() {
        let folders = vec![PathBuf::from("/home/me/code/proj")];
        assert_eq!(
            absolute("proj/src/main.rs", &folders),
            Some(PathBuf::from("/home/me/code/proj/src/main.rs"))
        );
        assert_eq!(
            absolute("proj/src/main.rs", &folders).map(|p| p.to_string_lossy().into_owned()),
            Some(native("/home/me/code/proj/src/main.rs"))
        );
        assert_eq!(absolute("other/src/main.rs", &folders), None);
        assert_eq!(absolute("/abs/x.rs", &folders), None);
    }

    // ---- against a threads file like Zed's ----

    fn zed_db(dir: &Path) -> (PathBuf, Connection) {
        std::fs::create_dir_all(dir).unwrap();
        let path = dir.join("threads.db");
        let conn = Connection::open(&path).unwrap();
        conn.execute_batch(
            "CREATE TABLE threads (id TEXT PRIMARY KEY, summary TEXT NOT NULL,
                updated_at TEXT NOT NULL, data_type TEXT NOT NULL, data BLOB NOT NULL,
                parent_id TEXT, folder_paths TEXT, folder_paths_order TEXT, created_at TEXT);",
        )
        .unwrap();
        (path, conn)
    }

    fn save(conn: &Connection, id: &str, parent: Option<&str>, t: &Value, at: &str) {
        let data = ruzstd::encoding::compress_to_vec(
            t.to_string().as_bytes(),
            ruzstd::encoding::CompressionLevel::Fastest,
        );
        conn.execute(
            "INSERT INTO threads (id, summary, updated_at, data_type, data, parent_id,
                folder_paths, folder_paths_order, created_at)
             VALUES (?1, 'Secret title', ?2, 'zstd', ?3, ?4, '/home/me/code/proj', '0', ?2)
             ON CONFLICT(id) DO UPDATE SET updated_at = excluded.updated_at,
                data = excluded.data",
            rusqlite::params![id, at, data, parent],
        )
        .unwrap();
    }

    fn poll(w: &mut Watcher, db: &Db) -> usize {
        w.stamp = None; // the file's time can stay the same within a test
        w.poll(db, Utc::now()).unwrap()
    }

    fn kinds(events: &[Event]) -> Vec<EventKind> {
        events.iter().map(|e| e.kind).collect()
    }

    #[test]
    fn records_what_zeds_agent_does_after_the_daemon_starts() {
        let dir = std::env::temp_dir().join(format!("hindsight-zed-{}", uuid::Uuid::now_v7()));
        let (path, conn) = zed_db(&dir);
        let db = Db::open_in_memory().unwrap();
        let start = Utc::now() - chrono::Duration::seconds(1);
        let now = Utc::now().to_rfc3339();

        // There before the daemon started: history, not recorded.
        let old = [user("u0", "an old prompt"), reply("old answer")];
        save(&conn, "th1", None, &thread(&old, 50), &now);
        let mut w = Watcher::new(path.clone());
        assert_eq!(poll(&mut w, &db), 0);

        // The same thread taken up again.
        let edit = json!({"path": "proj/src/lib.rs", "edits": [
            {"old_text": "fn a() {}", "new_text": "fn a() {}\nlet secret_line_from_zed = 42;"}
        ]});
        let mut msgs = old.to_vec();
        msgs.push(user("u1", "please change secret_function"));
        save(&conn, "th1", None, &thread(&msgs, 50), &format!("{now}1"));
        assert_eq!(poll(&mut w, &db), 2);
        msgs.push(tool("t1", "edit_file", edit));
        msgs.push(reply("Done."));
        save(&conn, "th1", None, &thread(&msgs, 80), &format!("{now}2"));
        assert_eq!(poll(&mut w, &db), 2);
        assert_eq!(poll(&mut w, &db), 0, "nothing changed");

        let events = db.events_since(start).unwrap();
        assert_eq!(
            kinds(&events),
            vec![
                EventKind::PromptSubmitted,
                EventKind::AgentRunStarted,
                EventKind::ToolUsed,
                EventKind::AgentRunFinished
            ]
        );
        assert!(events.iter().all(|e| e.source == Source::zed_agent()));
        assert!(events.iter().all(|e| e.project.as_deref() == Some("proj")));
        let prompt = &events[0].meta;
        assert_eq!(
            prompt.text_len,
            Some("please change secret_function".len() as u32)
        );
        let tool = &events[2].meta;
        assert_eq!(tool.tool_name.as_deref(), Some("edit_file"));
        assert_eq!((tool.lines_added, tool.lines_removed), (Some(2), Some(1)));
        assert_eq!(tool.language.as_deref(), Some("Rust"));
        let hasher = db.hasher().unwrap();
        assert_eq!(
            tool.entity_hash.as_deref(),
            Some(
                hasher
                    .hash(&native("/home/me/code/proj/src/lib.rs"))
                    .as_str()
            )
        );
        assert_eq!(tool.file_path.as_deref(), Some("src/lib.rs"));
        let fin = &events[3].meta;
        assert_eq!(fin.output_tokens, Some(30));
        assert_eq!(fin.model.as_deref(), Some("claude-sonnet-5-5"));
        assert!(fin.session_hash.is_some());
        assert_eq!(events[0].meta.session_hash, fin.session_hash);
        let stored = serde_json::to_string(&events).unwrap();
        for secret in [
            "secret_function",
            "secret_line",
            "/home/me",
            "Secret title",
            "th1",
            "mention",
        ] {
            assert!(!stored.contains(secret), "{secret}");
        }

        // A new thread, and a subagent it spawns: the subagent's messages aren't yours.
        save(
            &conn,
            "th2",
            None,
            &thread(&[user("u2", "new thread")], 0),
            &now,
        );
        save(
            &conn,
            "th3",
            Some("th2"),
            &thread(&[user("u3", "subagent task"), reply("sub done")], 4),
            &now,
        );
        assert_eq!(poll(&mut w, &db), 4);
        let events = db.events_since(start).unwrap();
        let prompts = events
            .iter()
            .filter(|e| e.kind == EventKind::PromptSubmitted)
            .count();
        assert_eq!(prompts, 2, "the subagent's task is no prompt of yours");

        // A thread from long ago, not read at the start, taken up again: only the prompt
        // just sent is new.
        let long_ago = "2025-01-01T00:00:00+00:00";
        let mut msgs = vec![user("v0", "ancient"), reply("ancient answer")];
        save(&conn, "th4", None, &thread(&msgs, 0), long_ago);
        let mut w = Watcher::new(path.clone());
        assert_eq!(poll(&mut w, &db), 0);
        msgs.push(user("v1", "again"));
        save(&conn, "th4", None, &thread(&msgs, 0), &now);
        let before = db.events_since(start).unwrap().len();
        assert_eq!(poll(&mut w, &db), 2);
        let events = db.events_since(start).unwrap();
        assert_eq!(events[before].meta.text_len, Some(5));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
