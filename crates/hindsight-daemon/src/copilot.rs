//! GitHub Copilot's agent: agent mode in VS Code, and the Copilot CLI.
//!
//! Both run the same runtime, so the same hooks, from `~/.copilot/hooks/*.json` (installed by
//! `connect`). Hooks named in PascalCase (`UserPromptSubmit`, `PostToolUse`, ...) are sent
//! Claude Code's field names, so most of [`translate`] is renaming and tidying:
//!
//! | Copilot              | as                     | notes                                       |
//! | -------------------- | ---------------------- | ------------------------------------------- |
//! | `UserPromptSubmit`   | `UserPromptSubmit`     | a subagent's prompt isn't yours             |
//! | `PostToolUse`        | `PostToolUse`          | tool names and inputs made Claude shaped    |
//! | `PostToolUseFailure` | `PostToolUseFailure`   | the error is never read                     |
//! | `Stop`               | `Stop`                 | not a subagent's; plus the run's usage      |
//!
//! Seen in VS Code 1.149 (its Copilot agent runs the Copilot CLI's runtime: its tools are
//! `view`, `powershell` and `apply_patch`, and the hooks' environment has `COPILOT_CLI`).
//! Both casings of every event fire when both are configured. The camelCase form has no event
//! name, so if it does arrive, the event is told from the fields it has.
//!
//! **Model, tokens, reply length and tool durations.** The hooks carry none of them. The
//! runtime logs each session to `session-state/<session>/events.jsonl` in Copilot's folder, and
//! the daemon reads that, read-only: on `Stop`, the lines added since the last read give the
//! run's model, tokens and the length of the text it showed, and on `PostToolUse` a call's
//! start and completion give how long it took.
//!
//! **Stopping the agent** runs no hook at all, not even `Stop` (seen in VS Code 1.149), but the
//! log gets an `abort` event with its time. At your next prompt the daemon reads the log on
//! from where it was, and each `abort` there becomes a finished run you stopped, at the time
//! it happened and with what it used.
//!
//! A log that isn't there or doesn't parse just means no usage.
//!
//! **Privacy:** as for the other agents. The prompt is read for a length and a keyed hash,
//! a tool call for its name, a keyed hash of one file path, line counts and the language.
//! A tool's result and its error are not fields of anything here, and of the log only numbers,
//! the model id, timestamps and the length of the reply are kept.

use std::io::{Read, Seek, SeekFrom};
use std::path::{Path, PathBuf};

use chrono::{DateTime, Utc};
use hindsight_core::pricing::Tokens;
use hindsight_core::privacy::Hasher;
use serde_json::{json, Map, Value};

use crate::db::Db;
use crate::hook::{HookInput, ReportedUsage};

fn text<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter()
        .find_map(|k| v.get(*k).and_then(Value::as_str))
        .filter(|s| !s.is_empty())
}

/// The event this payload is, as Claude Code names it. PascalCase hooks say so in
/// `hook_event_name`; camelCase ones don't, so it's read from the fields (a `preToolUse`,
/// which has a tool but no result, is none of ours).
fn event_name(v: &Value) -> Option<&'static str> {
    if let Some(given) = text(v, &["hook_event_name", "hookEventName"]) {
        let given = given.to_ascii_lowercase().replace('_', "");
        return match given.as_str() {
            "userpromptsubmit" | "userpromptsubmitted" => Some("UserPromptSubmit"),
            "posttooluse" => Some("PostToolUse"),
            "posttoolusefailure" => Some("PostToolUseFailure"),
            "stop" | "agentstop" => Some("Stop"),
            _ => None,
        };
    }
    let has = |keys: &[&str]| keys.iter().any(|k| v.get(*k).is_some());
    let tool = has(&["tool_name", "toolName"]);
    Some(if tool && has(&["error"]) {
        "PostToolUseFailure"
    } else if tool && has(&["tool_result", "toolResult", "tool_response"]) {
        "PostToolUse"
    } else if !tool && has(&["prompt"]) {
        "UserPromptSubmit"
    } else if has(&["stop_reason", "stopReason"]) {
        "Stop"
    } else {
        return None;
    })
}

/// A path as the editor names it: a relative one (the CLI's) from the working folder.
fn absolute(path: &str, cwd: Option<&str>) -> String {
    let b = path.as_bytes();
    let windows_drive =
        b.len() >= 3 && b[0].is_ascii_alphabetic() && b[1] == b':' && matches!(b[2], b'\\' | b'/');
    if windows_drive || path.starts_with('/') || path.starts_with("\\\\") {
        return path.to_string();
    }
    // Joined with the platform's separator, so its hash is the editor's for the same file.
    let rel = if cfg!(windows) {
        path.replace('/', "\\")
    } else {
        path.to_string()
    };
    match cwd {
        Some(c) => Path::new(c).join(rel).to_string_lossy().into_owned(),
        None => rel,
    }
}

/// The tool's input: an object, or (older CLIs) JSON in a string, or a plain string (a patch).
fn tool_args(v: &Value) -> Value {
    let args = ["tool_input", "toolArgs", "tool_args", "toolInput"]
        .iter()
        .find_map(|k| v.get(*k))
        .cloned()
        .unwrap_or(Value::Null);
    match args {
        Value::String(s) => match serde_json::from_str::<Value>(&s) {
            Ok(parsed @ Value::Object(_)) => parsed,
            _ => Value::String(s),
        },
        other => other,
    }
}

const PATH_KEYS: [&str; 4] = ["file_path", "filePath", "path", "notebook_path"];
const OLD_KEYS: [&str; 4] = ["old_string", "oldString", "old_str", "old_text"];
const NEW_KEYS: [&str; 4] = ["new_string", "newString", "new_str", "new_text"];

/// Copilot marks the code it leaves out of an `insert_edit_into_file` with a comment like
/// `// ...existing code...`. Those lines were not written, and are no line of its code.
fn written_lines(code: &str) -> String {
    code.lines()
        .filter(|l| !l.to_ascii_lowercase().contains("existing code"))
        .collect::<Vec<_>>()
        .join("\n")
}

/// A patch (`*** Begin Patch`, as `apply_patch` takes it) with the files it names written
/// absolutely: Copilot names them from the working folder, and a path's keyed hash is only
/// the editor's for the same file if it is absolute.
fn absolute_patch(patch: &str, cwd: Option<&str>) -> String {
    const HEADERS: [&str; 3] = ["*** Add File:", "*** Update File:", "*** Move to:"];
    patch
        .lines()
        .map(|line| {
            for h in HEADERS {
                if let Some(path) = line
                    .strip_prefix(h)
                    .map(str::trim)
                    .filter(|p| !p.is_empty())
                {
                    return format!("{h} {}", absolute(path, cwd));
                }
            }
            line.to_string()
        })
        .collect::<Vec<_>>()
        .join("\n")
}

fn is_patch(s: &str) -> bool {
    s.contains("*** Begin Patch") || s.contains("*** Update File:") || s.contains("*** Add File:")
}

/// A tool call as Claude Code would send it. The agent's file edits become `Edit`, `Write`,
/// `MultiEdit` and `apply_patch`, which is what `hook` counts lines of: `apply_patch` (VS Code's
/// Copilot agent and the CLI), which the PascalCase hooks call `Edit` and give the patch itself
/// as a plain string; the CLI's `edit`, `create` and `str_replace_editor`; and the file tools
/// of VS Code's older Local agent (`replace_string_in_file`, `create_file`,
/// `insert_edit_into_file`, `multi_replace_string_in_file`). Any other tool keeps its name and
/// passes on only the file it names, if it names one.
///
/// A `multi_replace_string_in_file` that changes several files is credited to the first.
fn tool(name: &str, args: &Value, cwd: Option<&str>) -> (String, Value) {
    // Whatever it's called, a patch is counted as one.
    let patch = args
        .as_str()
        .filter(|s| is_patch(s))
        .or_else(|| text(args, &["input", "command", "patch"]).filter(|s| is_patch(s)));
    if let Some(patch) = patch {
        let command = absolute_patch(patch, cwd);
        return ("apply_patch".into(), json!({ "command": command }));
    }
    let path = |a: &Value| text(a, &PATH_KEYS).map(|p| absolute(p, cwd));
    let one = |o: &Value, keys: &[&str]| text(o, keys).unwrap_or("").to_string();
    let file = |p: Option<String>, mut rest: Map<String, Value>| {
        if let Some(p) = p {
            rest.insert("file_path".into(), Value::String(p));
        }
        Value::Object(rest)
    };
    let edit = |a: &Value, old: String, new: String| {
        let mut m = Map::new();
        m.insert("old_string".into(), Value::String(old));
        m.insert("new_string".into(), Value::String(new));
        file(path(a), m)
    };
    let write = |a: &Value| {
        let mut m = Map::new();
        m.insert(
            "content".into(),
            Value::String(one(a, &["content", "file_text", "text"])),
        );
        file(path(a), m)
    };
    let lower = name.to_ascii_lowercase();
    // The CLI's one editor tool takes its operation in `command`.
    let lower = match (lower.as_str(), text(args, &["command"])) {
        ("str_replace_editor" | "str_replace_based_edit_tool", Some(c)) => c.to_string(),
        _ => lower,
    };
    match lower.as_str() {
        "replace_string_in_file" | "str_replace" | "edit" => (
            "Edit".into(),
            edit(args, one(args, &OLD_KEYS), one(args, &NEW_KEYS)),
        ),
        // These write new lines and take none away.
        "insert" => (
            "Edit".into(),
            edit(args, String::new(), one(args, &NEW_KEYS)),
        ),
        "insert_edit_into_file" => (
            "Edit".into(),
            edit(args, String::new(), written_lines(&one(args, &["code"]))),
        ),
        "create_file" | "create" | "write" => ("Write".into(), write(args)),
        "multi_replace_string_in_file" | "multiedit" => {
            let list = args
                .get("replacements")
                .or_else(|| args.get("edits"))
                .and_then(Value::as_array)
                .map(Vec::as_slice)
                .unwrap_or_default();
            let edits: Vec<Value> = list
                .iter()
                .map(|e| json!({"old_string": one(e, &OLD_KEYS), "new_string": one(e, &NEW_KEYS)}))
                .collect();
            let first = list.iter().find_map(path).or_else(|| path(args));
            let mut m = Map::new();
            m.insert("edits".into(), Value::Array(edits));
            ("MultiEdit".into(), file(first, m))
        }
        // A patch tool whose input isn't a patch: nothing to count.
        "apply_patch" => ("apply_patch".into(), json!({ "command": "" })),
        _ => (name.to_string(), file(path(args), Map::new())),
    }
}

/// The payload as Claude Code would have sent it. An event Hindsight doesn't use comes back
/// with no `hook_event_name`, which records nothing.
pub fn translate(v: &Value) -> HookInput {
    let Some(name) = event_name(v) else {
        return HookInput::default();
    };
    let mut input = HookInput {
        session_id: text(v, &["session_id", "sessionId"]).map(str::to_string),
        cwd: text(v, &["cwd"]).map(str::to_string),
        agent_id: text(v, &["agent_id", "agentId"]).map(str::to_string),
        ..HookInput::default()
    };
    let name = match name {
        "UserPromptSubmit" => {
            // A subagent's task is the agent prompting itself: `map_hook` takes it for a run
            // nobody prompted, because `agent_id` is set.
            input.prompt = Some(text(v, &["prompt"]).unwrap_or("").to_string());
            name
        }
        "PostToolUse" | "PostToolUseFailure" => {
            let args = tool_args(v);
            let raw = text(v, &["tool_name", "toolName"]).unwrap_or_default();
            let (as_name, as_input) = tool(raw, &args, input.cwd.as_deref());
            input.tool_name = Some(as_name);
            input.tool_input = Some(as_input);
            name
        }
        // A subagent finishing is not the run finishing.
        "Stop" if input.agent_id.is_none() => name,
        _ => return HookInput::default(),
    };
    input.hook_event_name = Some(name.into());
    input
}

// ---- where Copilot is -----------------------------------------------------------------------

/// VS Code's per-user data folders (`Code/User`, `Code - Insiders/User`).
pub fn vscode_user_dirs(home: &Path) -> Vec<PathBuf> {
    let base = if cfg!(windows) {
        std::env::var_os("APPDATA")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join("AppData").join("Roaming"))
    } else if cfg!(target_os = "macos") {
        home.join("Library").join("Application Support")
    } else {
        std::env::var_os("XDG_CONFIG_HOME")
            .filter(|v| !v.is_empty())
            .map(PathBuf::from)
            .unwrap_or_else(|| home.join(".config"))
    };
    ["Code", "Code - Insiders"]
        .iter()
        .map(|n| base.join(n).join("User"))
        .collect()
}

/// Where Copilot keeps its user files: `$COPILOT_HOME` or `~/.copilot`.
pub fn copilot_home(home: &Path) -> PathBuf {
    std::env::var_os("COPILOT_HOME")
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| home.join(".copilot"))
}

/// Whether Copilot is there to hook: the CLI has made its folder, or VS Code has the Copilot
/// Chat extension (installed, or Copilot Chat's own data folder, which is there when VS Code
/// bundles it).
pub fn installed(home: &Path) -> bool {
    installed_in(&copilot_home(home), home, &vscode_user_dirs(home))
}

fn installed_in(copilot_dir: &Path, home: &Path, user_dirs: &[PathBuf]) -> bool {
    let has_extension = |dir: &str| {
        std::fs::read_dir(home.join(dir).join("extensions")).is_ok_and(|mut d| {
            d.any(|e| {
                e.is_ok_and(|e| {
                    e.file_name()
                        .to_string_lossy()
                        .to_ascii_lowercase()
                        .starts_with("github.copilot")
                })
            })
        })
    };
    copilot_dir.is_dir()
        || has_extension(".vscode")
        || has_extension(".vscode-insiders")
        || user_dirs
            .iter()
            .any(|u| u.join("globalStorage").join("github.copilot-chat").is_dir())
}

// ---- the runtime's own log -----------------------------------------------------------------

// Copilot's runtime (the CLI's, which VS Code's Copilot agent runs too) logs each session to
// `session-state/<session id>/events.jsonl` in Copilot's folder, one JSON object per line:
// `user.message`, `assistant.message` (with the text it showed), `session.usage_record` (one
// per model call, with the model and its tokens), `tool.execution_start` and
// `tool.execution_complete`, and others Hindsight doesn't use.

/// Most of the log read in one go; a longer backlog is skipped, not parsed.
const MAX_LOG_READ: u64 = 64 * 1024 * 1024;
/// How far back from the end of the log a tool call's start is looked for.
const TOOL_TAIL: u64 = 512 * 1024;

/// A session's log, if `session` is the id of one. A session id is a UUID: nothing else may
/// name a path here.
fn log_path(copilot_dir: &Path, session: &str) -> Option<PathBuf> {
    let ok = !session.is_empty()
        && session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'));
    ok.then(|| {
        copilot_dir
            .join("session-state")
            .join(session)
            .join("events.jsonl")
    })
}

/// The bytes of `path` from `from` on, at most [`MAX_LOG_READ`] of them.
fn read_from(path: &Path, from: u64) -> Option<Vec<u8>> {
    let mut file = std::fs::File::open(path).ok()?;
    let len = file.metadata().ok()?.len();
    if from > len || len - from > MAX_LOG_READ {
        return None;
    }
    file.seek(SeekFrom::Start(from)).ok()?;
    let mut bytes = Vec::with_capacity(usize::try_from(len - from).ok()?);
    file.read_to_end(&mut bytes).ok()?;
    Some(bytes)
}

/// A model id Hindsight stores: only the characters an event allows.
fn model_id(raw: &str) -> Option<String> {
    let id = raw.rsplit('/').next()?;
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']'));
    ok.then(|| id.to_string())
}

/// A run you stopped, as the log says: an `abort` event, and what the run used before it.
#[derive(Debug, PartialEq)]
struct Stopped {
    at: Option<DateTime<Utc>>,
    tokens: Tokens,
    model: Option<String>,
    reply_chars: u64,
    /// Just after the `abort` line.
    next_offset: u64,
}

/// What a stretch of the log says a run used.
#[derive(Debug, Default, PartialEq)]
struct RunUsage {
    /// Runs stopped before it, which it doesn't include.
    stopped: Vec<Stopped>,
    tokens: Tokens,
    /// The model of the last call.
    model: Option<String>,
    /// Characters of text the agent showed.
    reply_chars: u64,
    /// Just after the last complete line: where the next read starts.
    next_offset: u64,
}

/// The usage in `bytes`, which start at byte `base` of the log. A line that isn't complete
/// yet is left for the next read, and one that isn't JSON is skipped. With `from_last_prompt`
/// (a first read of a session, whose log may go back before the run) only what follows the
/// last `user.message` counts, and a stopped run has only what followed its own.
///
/// Copilot counts cached tokens inside `inputTokens` (a call with `cacheWriteTokens` of 16863
/// has an `inputTokens` of 16866), while Hindsight keeps them apart, as Anthropic counts them.
fn parse_usage(bytes: &[u8], base: u64, from_last_prompt: bool) -> RunUsage {
    let mut out = RunUsage {
        next_offset: base,
        ..RunUsage::default()
    };
    let mut pos = 0;
    while let Some(nl) = bytes[pos..].iter().position(|b| *b == b'\n') {
        let line = &bytes[pos..pos + nl];
        pos += nl + 1;
        out.next_offset = base + pos as u64;
        let Ok(e) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let data = e.get("data");
        match e.get("type").and_then(Value::as_str) {
            // What came before a prompt is an earlier run's. The runs stopped before it are
            // kept: those are told apart by when they stopped (see `stopped_runs`).
            Some("user.message") if from_last_prompt => {
                out.tokens = Tokens::default();
                out.model = None;
                out.reply_chars = 0;
            }
            Some("abort") => {
                let at = e
                    .get("timestamp")
                    .and_then(Value::as_str)
                    .and_then(|t| DateTime::parse_from_rfc3339(t).ok())
                    .map(|t| t.with_timezone(&Utc));
                out.stopped.push(Stopped {
                    at,
                    tokens: std::mem::take(&mut out.tokens),
                    model: out.model.take(),
                    reply_chars: std::mem::take(&mut out.reply_chars),
                    next_offset: out.next_offset,
                });
            }
            Some("assistant.message") => {
                out.reply_chars += data
                    .and_then(|d| d.get("content"))
                    .and_then(Value::as_str)
                    .map_or(0, |t| t.chars().count() as u64);
            }
            Some("session.usage_record") => {
                let Some(u) = data.and_then(|d| d.get("usage")) else {
                    continue;
                };
                let n = |k: &str| u.get(k).and_then(Value::as_u64).unwrap_or(0);
                let (read, write) = (n("cacheReadTokens"), n("cacheWriteTokens"));
                out.tokens.input += n("inputTokens").saturating_sub(read + write);
                out.tokens.output += n("outputTokens");
                out.tokens.cache_read += read;
                out.tokens.cache_write += write;
                if let Some(m) = text(u, &["model"]).and_then(model_id) {
                    out.model = Some(m);
                }
            }
            _ => {}
        }
    }
    out
}

/// Where Copilot keeps its files, for a hook running under it: `COPILOT_HOME` is in its
/// environment.
fn copilot_dir() -> Option<PathBuf> {
    Some(copilot_home(directories::BaseDirs::new()?.home_dir()))
}

/// What the run that just stopped used: the log's lines since the last time it was read for
/// this session (`copilot_log:<session>` in the local database holds where it got to), so a
/// second `Stop` or a log read twice never counts anything twice. Nothing if the session has
/// no log, or the log has nothing new.
pub fn run_usage(db: &Db, hasher: &Hasher, input: &HookInput) -> Option<ReportedUsage> {
    run_usage_in(db, hasher, input, &copilot_dir()?)
}

fn run_usage_in(
    db: &Db,
    hasher: &Hasher,
    input: &HookInput,
    copilot_dir: &Path,
) -> Option<ReportedUsage> {
    let session = input.session_id.as_deref()?;
    let path = log_path(copilot_dir, session)?;
    let key = format!("copilot_log:{}", hasher.hash(session));
    let stored = db
        .kv_get(&key)
        .ok()?
        .and_then(|v| v.parse::<u64>().ok())
        .filter(|o| std::fs::metadata(&path).is_ok_and(|m| *o <= m.len()));
    let bytes = read_from(&path, stored.unwrap_or(0))?;
    let used = parse_usage(&bytes, stored.unwrap_or(0), stored.is_none());
    db.kv_set(&key, &used.next_offset.to_string()).ok()?;
    if used.tokens.total() == 0 && used.reply_chars == 0 {
        return None;
    }
    Some(ReportedUsage {
        model: used.model,
        reply_chars: Some(used.reply_chars),
        input: used.tokens.input,
        output: used.tokens.output,
        cache_read: used.tokens.cache_read,
        cache_write: used.tokens.cache_write,
    })
}

/// A run you stopped, with what it used.
pub struct StoppedRun {
    /// When the log says you stopped it.
    pub at: Option<DateTime<Utc>>,
    pub usage: ReportedUsage,
}

/// The runs of this session you stopped since the log was last read, for a prompt to find:
/// stopping runs no hook. The log is read on from where the last read got to, which then
/// moves past the last `abort`, so the next `Stop` counts only what came after. A session
/// the daemon hasn't read before has none: runs from before it was looking aren't its.
pub fn stopped_runs(db: &Db, hasher: &Hasher, input: &HookInput) -> Vec<StoppedRun> {
    copilot_dir()
        .and_then(|dir| stopped_runs_in(db, hasher, input, &dir))
        .unwrap_or_default()
}

fn stopped_runs_in(
    db: &Db,
    hasher: &Hasher,
    input: &HookInput,
    copilot_dir: &Path,
) -> Option<Vec<StoppedRun>> {
    let session = input.session_id.as_deref()?;
    let path = log_path(copilot_dir, session)?;
    let key = format!("copilot_log:{}", hasher.hash(session));
    let stored = db.kv_get(&key).ok()?.and_then(|v| v.parse::<u64>().ok());
    // A session not read before (its first run was stopped, so no `Stop` read it): its log
    // from the start, but only the stops after Hindsight first saw the session. Earlier ones
    // belong to a run from before it was looking.
    let first = match stored {
        Some(_) => None,
        None => Some(
            db.first_session_event(
                &hasher.hash(session),
                chrono::Utc::now() - chrono::Duration::days(7),
            )
            .ok()??,
        ),
    };
    let from = stored.unwrap_or(0);
    // Read from the start, a stopped run used only what followed its own prompt, not what
    // the session's earlier runs did before Hindsight was looking.
    let parsed = parse_usage(&read_from(&path, from)?, from, stored.is_none());
    let last = parsed.stopped.last()?.next_offset;
    db.kv_set(&key, &last.to_string()).ok()?;
    Some(
        parsed
            .stopped
            .into_iter()
            .filter(|s| match (first, s.at) {
                (Some(first), Some(at)) => at >= first,
                (Some(_), None) => false,
                (None, _) => true,
            })
            .map(|s| StoppedRun {
                at: s.at,
                usage: ReportedUsage {
                    model: s.model,
                    reply_chars: Some(s.reply_chars),
                    input: s.tokens.input,
                    output: s.tokens.output,
                    cache_read: s.tokens.cache_read,
                    cache_write: s.tokens.cache_write,
                },
            })
            .collect(),
    )
}

/// When a hook says it ran, in unix ms: Copilot sends milliseconds in the camelCase form and
/// an ISO time in the PascalCase one.
fn at_ms(v: &Value) -> Option<i64> {
    match v.get("timestamp")? {
        Value::Number(n) => n.as_i64(),
        Value::String(s) => chrono::DateTime::parse_from_rfc3339(s)
            .ok()
            .map(|t| t.timestamp_millis()),
        _ => None,
    }
}

/// How long the tool call a `PostToolUse` hook is about took, from the log: when it started,
/// until it completed, or until the hook ran if its completion isn't logged yet. Hooks carry
/// no duration of their own.
pub fn tool_duration(v: &Value) -> Option<u64> {
    tool_duration_in(v, &copilot_dir()?)
}

fn tool_duration_in(v: &Value, copilot_dir: &Path) -> Option<u64> {
    let call = text(v, &["tool_use_id", "toolCallId"])?;
    let path = log_path(copilot_dir, text(v, &["session_id", "sessionId"])?)?;
    let len = std::fs::metadata(&path).ok()?.len();
    let tail = read_from(&path, len.saturating_sub(TOOL_TAIL))?;
    let (mut started, mut completed) = (None, None);
    for line in tail.split(|b| *b == b'\n') {
        // Only the lines of this call are parsed.
        if !line.windows(call.len()).any(|w| w == call.as_bytes()) {
            continue;
        }
        let Ok(e) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if e.pointer("/data/toolCallId").and_then(Value::as_str) != Some(call) {
            continue;
        }
        let at = e
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|t| chrono::DateTime::parse_from_rfc3339(t).ok())
            .map(|t| t.timestamp_millis());
        match e.get("type").and_then(Value::as_str) {
            Some("tool.execution_start") => started = at,
            Some("tool.execution_complete") => completed = at,
            _ => {}
        }
    }
    let ms = completed.or_else(|| at_ms(v))? - started?;
    // A clock that went backwards, or a call from another day, is no duration.
    u64::try_from(ms).ok().filter(|ms| *ms <= 24 * 3600 * 1000)
}

#[cfg(test)]
mod tests {
    use super::*;
    use hindsight_core::{Event, EventKind, Source};

    fn hasher() -> Hasher {
        Hasher::new([5; 32])
    }

    fn events(v: &Value) -> Vec<Event> {
        crate::hook::map_hook(
            &translate(v),
            Source::copilot(),
            chrono::Utc::now(),
            &hasher(),
        )
    }

    fn kinds(e: &[Event]) -> Vec<EventKind> {
        e.iter().map(|e| e.kind).collect()
    }

    /// A PascalCase payload, as the docs describe it (a placeholder folder and session).
    fn payload(event: &str, extra: Value) -> Value {
        let mut v = json!({
            "hook_event_name": event, "session_id": "5e55-1011",
            "timestamp": "2026-12-17T10:00:00.000Z", "cwd": "/home/me/code/demo"
        });
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        v
    }

    fn tool_event(name: &str, args: Value) -> Event {
        let v = payload(
            "PostToolUse",
            json!({"tool_name": name, "tool_input": args,
            "tool_result": {"result_type": "success", "text_result_for_llm": "OUTPUT-SECRET"}}),
        );
        events(&v).remove(0)
    }

    #[test]
    fn a_prompt_starts_a_run_and_its_text_is_never_stored() {
        let v = payload(
            "UserPromptSubmit",
            json!({"prompt": "rename the frobnicate widget"}),
        );
        let e = events(&v);
        assert_eq!(
            kinds(&e),
            [EventKind::PromptSubmitted, EventKind::AgentRunStarted]
        );
        assert_eq!(e[0].meta.text_len, Some(28));
        assert_eq!(
            e[0].meta.content_hash,
            Some(hasher().hash("rename the frobnicate widget"))
        );
        assert_eq!(e[0].project.as_deref(), Some("demo"));
        assert!(e.iter().all(|e| e.source == Source::copilot()));
        let stored = serde_json::to_string(&e).unwrap();
        assert!(!stored.contains("frobnicate") && !stored.contains("rename"));
        assert!(
            !stored.contains("5e55-1011"),
            "the session id is only ever hashed"
        );
    }

    #[test]
    fn the_camel_case_form_is_told_from_its_fields() {
        let prompt = json!({"sessionId": "s1", "timestamp": 1799999000000_i64,
            "cwd": "/home/me/code/demo", "prompt": "do the thing"});
        assert_eq!(
            kinds(&events(&prompt)),
            [EventKind::PromptSubmitted, EventKind::AgentRunStarted]
        );
        let tool = json!({"sessionId": "s1", "cwd": "/home/me/code/demo", "toolName": "view",
            "toolArgs": "{\"path\": \"/home/me/code/demo/src/lib.rs\"}",
            "toolResult": {"resultType": "success", "textResultForLlm": "x"}});
        let e = events(&tool);
        assert_eq!(e[0].meta.tool_name.as_deref(), Some("view"));
        assert_eq!(
            e[0].meta.language.as_deref(),
            Some("Rust"),
            "toolArgs in a string"
        );
        let failure =
            json!({"sessionId": "s1", "toolName": "bash", "toolArgs": {}, "error": "boom"});
        assert_eq!(events(&failure)[0].meta.tool_failed, Some(true));
        let stop = json!({"sessionId": "s1", "transcriptPath": "/x", "stopReason": "end_turn"});
        assert_eq!(kinds(&events(&stop)), [EventKind::AgentRunFinished]);
        // A tool about to run, which has no result yet, and unknown events: nothing.
        let pre = json!({"sessionId": "s1", "toolName": "bash", "toolArgs": {}});
        assert!(events(&pre).is_empty());
        assert!(events(&payload("PreCompact", json!({}))).is_empty());
        assert!(events(&json!({})).is_empty());
    }

    #[test]
    fn a_subagent_is_the_agent_prompting_itself() {
        let v = payload(
            "UserPromptSubmit",
            json!({"prompt": "search the repo", "agent_id": "a1"}),
        );
        assert_eq!(kinds(&events(&v)), [EventKind::AgentRunStarted]);
        assert!(events(&payload("Stop", json!({"agent_id": "a1"}))).is_empty());
        assert_eq!(
            kinds(&events(&payload(
                "Stop",
                json!({"stop_reason": "end_turn"})
            ))),
            [EventKind::AgentRunFinished]
        );
    }

    #[test]
    fn vs_codes_edits_are_counted_and_hashed_by_their_absolute_path() {
        let h = hasher();
        let abs = "/home/me/code/demo/src/lib.rs";
        let e = tool_event(
            "replace_string_in_file",
            json!({"filePath": abs, "oldString": "fn a() {}", "newString": "fn a() {}\nfn b() {}\n", "explanation": "why"}),
        );
        assert_eq!(e.meta.tool_name.as_deref(), Some("Edit"));
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(2), Some(1))
        );
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        assert_eq!(e.meta.entity_hash, Some(h.hash(abs)));

        let e = tool_event(
            "create_file",
            json!({"filePath": abs, "content": "a\nb\nc"}),
        );
        assert_eq!(e.meta.tool_name.as_deref(), Some("Write"));
        assert_eq!(e.meta.lines_added, Some(3));

        // Copilot's elisions are not lines it wrote.
        let e = tool_event(
            "insert_edit_into_file",
            json!({"filePath": abs, "code": "// ...existing code...\nfn c() {}\n// ...existing code..."}),
        );
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(1), Some(0))
        );

        let e = tool_event(
            "multi_replace_string_in_file",
            json!({"replacements": [
                {"filePath": abs, "oldString": "x", "newString": "y\nz"},
                {"filePath": "/home/me/code/demo/b.rs", "oldString": "p", "newString": "q"}]}),
        );
        assert_eq!(e.meta.tool_name.as_deref(), Some("MultiEdit"));
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(3), Some(2))
        );
        assert_eq!(e.meta.entity_hash, Some(h.hash(abs)));

        let patch =
            "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-old\n+new\n+newer\n*** End Patch";
        let e = tool_event("apply_patch", json!({"input": patch, "explanation": "e"}));
        assert_eq!(e.meta.tool_name.as_deref(), Some("apply_patch"));
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(2), Some(1))
        );
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        let as_string = tool_event("apply_patch", json!(patch));
        assert_eq!(as_string.meta.lines_added, Some(2));
    }

    #[test]
    fn the_clis_edit_tools_work_from_a_relative_path() {
        let rel = if cfg!(windows) {
            r"src\main.py"
        } else {
            "src/main.py"
        };
        let e = tool_event(
            "edit",
            json!({"path": "src/main.py", "old_str": "a", "new_str": "b\nc"}),
        );
        assert_eq!(e.meta.tool_name.as_deref(), Some("Edit"));
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(2), Some(1))
        );
        assert_eq!(e.meta.language.as_deref(), Some("Python"));
        let want = Path::new("/home/me/code/demo").join(rel);
        assert_eq!(
            e.meta.entity_hash,
            Some(hasher().hash(&want.to_string_lossy()))
        );

        let e = tool_event(
            "create",
            json!({"path": "new.py", "file_text": "x = 1\ny = 2"}),
        );
        assert_eq!(
            (e.meta.tool_name.as_deref(), e.meta.lines_added),
            (Some("Write"), Some(2))
        );
        let e = tool_event(
            "str_replace_editor",
            json!({"command": "str_replace", "path": "a.py", "old_str": "1", "new_str": "2"}),
        );
        assert_eq!(e.meta.tool_name.as_deref(), Some("Edit"));
        let e = tool_event(
            "str_replace_editor",
            json!({"command": "view", "path": "a.py"}),
        );
        assert_eq!(
            (e.meta.tool_name.as_deref(), e.meta.lines_added),
            (Some("str_replace_editor"), None)
        );
    }

    #[test]
    fn other_tools_keep_their_name_and_only_a_file() {
        let e = tool_event(
            "read_file",
            json!({"filePath": "/home/me/code/demo/web/app.ts", "startLine": 1}),
        );
        assert_eq!(e.meta.tool_name.as_deref(), Some("read_file"));
        assert_eq!(e.meta.language.as_deref(), Some("TypeScript"));
        assert_eq!(e.meta.lines_added, None);
        let e = tool_event(
            "run_in_terminal",
            json!({"command": "echo COMMAND-SECRET", "isBackground": false}),
        );
        assert_eq!(
            (e.meta.tool_name.as_deref(), e.meta.entity_hash.as_deref()),
            (Some("run_in_terminal"), None)
        );
        let stored = serde_json::to_string(&e).unwrap();
        assert!(!stored.contains("SECRET"));
    }

    #[test]
    fn what_copilot_edits_is_remembered_for_the_review_credit_and_the_kept_lines() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let now = chrono::Utc::now();
        // A folder as this platform writes one: on Windows a path needs its drive.
        let folder = if cfg!(windows) {
            r"C:\Users\me\code\demo"
        } else {
            "/home/me/code/demo"
        };
        // The CLI names its file from the working folder; the editor reports it absolute.
        let v = payload(
            "PostToolUse",
            json!({"cwd": folder, "tool_name": "edit", "tool_input": {"path": "src/lib.rs",
                "old_str": "fn one() {}", "new_str": "fn one() {}\nfn a_new_function() {}"}}),
        );
        let input = translate(&v);
        let (tool, ti) = (
            input.tool_name.as_deref().unwrap(),
            input.tool_input.as_ref().unwrap(),
        );
        let paths = crate::hook::edited_paths(tool, ti);
        assert_eq!(paths.len(), 1);
        crate::review::note_agent_edit(&db, &h, paths[0], input.cwd.as_deref(), now).unwrap();
        let abs = Path::new(folder).join(if cfg!(windows) {
            r"src\lib.rs"
        } else {
            "src/lib.rs"
        });
        let abs = abs.to_string_lossy();
        assert!(crate::review::take_agent_edit(&db, &h, &abs, now).unwrap());
        // Reviewed once: the credit is spent.
        assert!(!crate::review::take_agent_edit(&db, &h, &abs, now).unwrap());
        // The lines it wrote are remembered, hashed, to see later how many were kept.
        assert_eq!(
            crate::hook::ai_line_hashes(&input, &h),
            [crate::hook::line_hash(&h, "fn a_new_function() {}")]
        );
        // Reading a file changes nothing.
        let read = translate(&payload(
            "PostToolUse",
            json!({"tool_name": "read_file", "tool_input": {"filePath": "/x/a.rs"}}),
        ));
        assert!(
            crate::hook::edited_paths("read_file", read.tool_input.as_ref().unwrap()).is_empty()
        );
    }

    #[test]
    fn a_failed_call_is_flagged_and_its_error_never_read() {
        let v = payload(
            "PostToolUseFailure",
            json!({"tool_name": "run_in_terminal",
            "tool_input": {"command": "make"}, "error": "ERROR-SECRET"}),
        );
        let input = translate(&v);
        assert_eq!(input.hook_event_name.as_deref(), Some("PostToolUseFailure"));
        let e = events(&v);
        assert_eq!(e[0].meta.tool_failed, Some(true));
        assert!(!serde_json::to_string(&e).unwrap().contains("SECRET"));
        assert!(!format!("{input:?}").contains("SECRET"));
    }

    #[test]
    fn events_hindsight_does_not_use_record_nothing() {
        for name in [
            "SessionStart",
            "PreToolUse",
            "SessionEnd",
            "SubagentStop",
            "PreCompact",
        ] {
            let v = payload(
                name,
                json!({"reason": "abort", "tool_name": "Bash", "source": "new"}),
            );
            assert!(translate(&v).hook_event_name.is_none(), "{name}");
            assert!(events(&v).is_empty(), "{name}");
        }
    }

    #[test]
    fn stopping_the_agent_is_found_in_the_log_at_the_next_prompt() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let dir = temp_dir("abort");
        let path = write_log(&dir, &jsonl(&log_lines()));
        // A run that finished, read at its `Stop`: the log is known up to here.
        assert!(run_usage_in(&db, &h, &stop(), &dir).is_some());
        let prompt = translate(&payload("UserPromptSubmit", json!({"prompt": "go on"})));

        // The next run: you stopped it. No hook ran for that.
        let mut lines = log_lines();
        lines.extend([
            json!({"type": "user.message", "data": {"content": "go on"}}),
            usage_line("2026-12-17T10:05:01.000Z", "gpt-6-luna", 500, 50, 0, 0),
            json!({"type": "assistant.message", "data": {"content": "Working."}}),
            json!({"type": "tool.execution_start", "timestamp": "2026-12-17T10:05:02.000Z", "data": {"toolCallId": "call-2"}}),
            json!({"type": "abort", "timestamp": "2026-12-17T10:06:00.500Z", "data": {"reason": "user_initiated"}}),
            json!({"type": "assistant.turn_end", "data": {}}),
        ]);
        std::fs::write(&path, jsonl(&lines)).unwrap();
        let stopped = stopped_runs_in(&db, &h, &prompt, &dir).unwrap();
        assert_eq!(stopped.len(), 1);
        let at = stopped[0].at.unwrap();
        assert_eq!(at.to_rfc3339(), "2026-12-17T10:06:00.500+00:00");
        let u = &stopped[0].usage;
        assert_eq!((u.input, u.output, u.reply_chars), (500, 50, Some(8)));
        assert_eq!(u.model.as_deref(), Some("gpt-6-luna"));
        // Found once: the log is read on from after the abort.
        assert!(stopped_runs_in(&db, &h, &prompt, &dir).is_none());

        // It becomes a finished run that you stopped, at the time it happened.
        let mut fin =
            hindsight_core::Event::new(at, Source::copilot(), EventKind::AgentRunFinished);
        fin.meta.interrupts = Some(1);
        crate::attach_usage(&mut fin, &u.tokens(), u.model.clone());
        crate::attach_reply(&mut fin, u.reply_chars.unwrap());
        assert!(fin.check_text().is_ok());

        // The run after it counts only what came after the abort.
        lines.extend([
            json!({"type": "user.message", "data": {"content": "again"}}),
            usage_line("2026-12-17T10:07:00.000Z", "gpt-6-luna", 10, 1, 0, 0),
            json!({"type": "assistant.message", "data": {"content": "done"}}),
        ]);
        std::fs::write(&path, jsonl(&lines)).unwrap();
        let next = run_usage_in(&db, &h, &stop(), &dir).unwrap();
        assert_eq!(
            (next.input, next.output, next.reply_chars),
            (10, 1, Some(4))
        );

        // Seen only at its `Stop` (no prompt looked first): the stopped run's usage is not the
        // new run's.
        let parsed = parse_usage(jsonl(&lines).as_bytes(), 0, false);
        assert_eq!(parsed.stopped.len(), 1);
        assert_eq!(parsed.tokens.output, 1);
        // A session the daemon hasn't read before, and hasn't recorded anything of, has none.
        let fresh = Db::open_in_memory().unwrap();
        assert!(stopped_runs_in(&fresh, &h, &prompt, &dir).is_none());
        // One it has (this prompt's session had a first event before the stop) has the stop.
        let seen = Db::open_in_memory().unwrap();
        let before = hindsight_core::Event::new(
            "2026-12-17T10:00:00Z".parse().unwrap(),
            Source::copilot(),
            EventKind::AgentRunStarted,
        );
        let mut before = before;
        before.meta.session_hash = Some(h.hash("5e55-1011"));
        seen.insert_event(&before).unwrap();
        let first_read = stopped_runs_in(&seen, &h, &prompt, &dir).unwrap();
        assert_eq!(first_read.len(), 1);
        // Read from the log's start, the stopped run is only what followed its prompt: not
        // the earlier run's tokens and replies, which no run recorded here used.
        let u = &first_read[0].usage;
        assert_eq!((u.input, u.output, u.reply_chars), (500, 50, Some(8)));
        let _ = std::fs::remove_dir_all(dir);
    }

    // ---- the runtime's log ----

    fn temp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("hindsight-copilot-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    fn usage_line(at: &str, model: &str, input: u64, output: u64, read: u64, write: u64) -> Value {
        json!({"type": "session.usage_record", "timestamp": at, "data": {"usage": {
            "model": model, "inputTokens": input, "outputTokens": output,
            "cacheReadTokens": read, "cacheWriteTokens": write, "reasoningTokens": 5,
            "initiator": "user", "copilotUsage": {"totalNanoAiu": 1}}}})
    }

    /// A session's log, as the runtime writes it (made-up text and ids).
    fn log_lines() -> Vec<Value> {
        vec![
            json!({"type": "session.start", "data": {"sessionId": "5e55-1011"}}),
            json!({"type": "user.message", "data": {"content": "PROMPT-SECRET", "transformedContent": "TRANSFORMED-SECRET"}}),
            usage_line(
                "2026-12-17T10:00:01.000Z",
                "gpt-6-luna",
                16866,
                119,
                0,
                16863,
            ),
            json!({"type": "assistant.message", "data": {"content": "Looking at it.", "reasoningText": "THINKING-SECRET",
                "toolRequests": [{"toolCallId": "call-1", "name": "view", "arguments": {"path": "PATH-SECRET"}}]}}),
            json!({"type": "tool.execution_start", "timestamp": "2026-12-17T10:00:02.000Z", "data": {"toolCallId": "call-1", "toolName": "view"}}),
            json!({"type": "tool.execution_complete", "timestamp": "2026-12-17T10:00:02.750Z",
                "data": {"toolCallId": "call-1", "success": true, "result": {"content": "OUTPUT-SECRET"}}}),
            usage_line(
                "2026-12-17T10:00:04.000Z",
                "gpt-6-luna",
                17056,
                124,
                16863,
                190,
            ),
            json!({"type": "assistant.message", "data": {"content": "Done.", "toolRequests": []}}),
        ]
    }

    fn jsonl(lines: &[Value]) -> String {
        lines.iter().map(|l| l.to_string() + "\n").collect()
    }

    #[test]
    fn a_runs_usage_is_read_from_the_log_with_cached_tokens_apart() {
        let text = jsonl(&log_lines());
        let u = parse_usage(text.as_bytes(), 0, false);
        assert_eq!(
            u,
            RunUsage {
                // 16866 - 16863, and 17056 - 16863 - 190: only what wasn't cached.
                tokens: Tokens {
                    input: 3 + 3,
                    output: 243,
                    cache_read: 16863,
                    cache_write: 17053
                },
                model: Some("gpt-6-luna".into()),
                reply_chars: "Looking at it.".len() as u64 + "Done.".len() as u64,
                next_offset: text.len() as u64,
                stopped: Vec::new(),
            }
        );
    }

    #[test]
    fn a_first_read_counts_from_the_last_prompt_and_a_line_not_finished_waits() {
        let mut lines = log_lines();
        // An earlier run of the same session, before the daemon was looking.
        lines.splice(
            1..1,
            [
                json!({"type": "user.message", "data": {"content": "old"}}),
                usage_line("2026-12-17T09:00:00.000Z", "old-model", 1000, 1000, 0, 0),
            ],
        );
        let text = jsonl(&lines);
        let first = parse_usage(text.as_bytes(), 0, true);
        assert_eq!(
            (first.tokens.output, first.model.as_deref()),
            (243, Some("gpt-6-luna"))
        );
        // Reading on from a stored offset counts everything after it.
        let all = parse_usage(text.as_bytes(), 0, false);
        assert_eq!(all.tokens.output, 1243);

        // The last line isn't finished: it's not consumed, and not lost.
        let cut = &text.as_bytes()[..text.len() - 10];
        let part = parse_usage(cut, 0, true);
        assert_eq!(part.reply_chars, "Looking at it.".len() as u64);
        let rest = parse_usage(
            &text.as_bytes()[part.next_offset as usize..],
            part.next_offset,
            false,
        );
        assert_eq!(rest.reply_chars, "Done.".len() as u64);
        assert_eq!(rest.next_offset, text.len() as u64);

        // A line that isn't JSON is skipped.
        let junk = format!("not json\n{{\"type\": \"user.message\"\n{text}");
        assert_eq!(parse_usage(junk.as_bytes(), 0, true).tokens.output, 243);
    }

    fn stop() -> HookInput {
        translate(&payload("Stop", json!({"stop_reason": "end_turn"})))
    }

    fn write_log(dir: &Path, lines: &str) -> PathBuf {
        let path = dir
            .join("session-state")
            .join("5e55-1011")
            .join("events.jsonl");
        std::fs::create_dir_all(path.parent().unwrap()).unwrap();
        std::fs::write(&path, lines).unwrap();
        path
    }

    #[test]
    fn stop_takes_what_the_run_used_from_the_log_once_and_nothing_else() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let dir = temp_dir("usage");
        let path = write_log(&dir, &jsonl(&log_lines()));
        let u = run_usage_in(&db, &h, &stop(), &dir).unwrap();
        assert_eq!(
            (u.input, u.output, u.cache_read, u.cache_write),
            (6, 243, 16863, 17053)
        );
        assert_eq!(
            (u.model.as_deref(), u.reply_chars),
            (Some("gpt-6-luna"), Some(19))
        );
        // A second Stop with nothing new: nothing.
        assert!(run_usage_in(&db, &h, &stop(), &dir).is_none());

        // It lands on the finished run, and none of the log's text does.
        let mut input = stop();
        input.agent_usage = Some(u);
        let mut e = crate::hook::map_hook(&input, Source::copilot(), chrono::Utc::now(), &h);
        let usage = input.agent_usage.as_ref().unwrap();
        crate::attach_usage(&mut e[0], &usage.tokens(), usage.model.clone());
        crate::attach_reply(&mut e[0], usage.reply_chars.unwrap());
        assert!(e[0].check_text().is_ok());
        assert_eq!(
            (e[0].meta.output_tokens, e[0].meta.reply_len),
            (Some(243), Some(19))
        );
        let stored = serde_json::to_string(&e).unwrap();
        for marker in [
            "PROMPT-SECRET",
            "TRANSFORMED",
            "THINKING",
            "PATH-SECRET",
            "OUTPUT-SECRET",
            "Looking",
        ] {
            assert!(!stored.contains(marker), "{marker} leaked");
        }

        // The next run is what the log gained since.
        let mut more = log_lines();
        more.extend([
            json!({"type": "user.message", "data": {"content": "again"}}),
            usage_line("2026-12-17T10:05:00.000Z", "gpt-6-luna", 100, 7, 0, 0),
            json!({"type": "assistant.message", "data": {"content": "ok"}}),
        ]);
        std::fs::write(&path, jsonl(&more)).unwrap();
        let next = run_usage_in(&db, &h, &stop(), &dir).unwrap();
        assert_eq!(
            (next.input, next.output, next.reply_chars),
            (100, 7, Some(2))
        );
        // A log that started over (shorter than where we got to) is read from its start.
        std::fs::write(&path, jsonl(&log_lines()[..3])).unwrap();
        assert_eq!(run_usage_in(&db, &h, &stop(), &dir).unwrap().output, 119);
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_session_without_a_log_or_with_an_odd_id_has_no_usage() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let dir = temp_dir("nolog");
        assert!(run_usage_in(&db, &h, &stop(), &dir).is_none());
        for id in ["../../etc", "a/b", "", "a b"] {
            let mut input = stop();
            input.session_id = Some(id.into());
            assert!(run_usage_in(&db, &h, &input, &dir).is_none(), "{id:?}");
            assert!(log_path(&dir, id).is_none(), "{id:?}");
        }
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_tool_call_takes_as_long_as_the_log_says() {
        let dir = temp_dir("duration");
        write_log(&dir, &jsonl(&log_lines()));
        let hook = |extra: Value| {
            payload(
                "PostToolUse",
                json!({"tool_name": "Read", "tool_use_id": "call-1"}),
            )
            .as_object()
            .unwrap()
            .iter()
            .chain(extra.as_object().unwrap())
            .map(|(k, v)| (k.clone(), v.clone()))
            .collect::<Value>()
        };
        let v = hook(json!({"session_id": "5e55-1011"}));
        assert_eq!(tool_duration_in(&v, &dir), Some(750));
        // The camelCase form names the call and the time differently.
        let camel = json!({"sessionId": "5e55-1011", "toolCallId": "call-1", "timestamp": 1_800_000_000_000_i64});
        assert_eq!(tool_duration_in(&camel, &dir), Some(750));
        // Completion not logged yet: until the hook ran.
        let mut lines = log_lines();
        lines.remove(5);
        write_log(&dir, &jsonl(&lines));
        let v = hook(json!({"session_id": "5e55-1011", "timestamp": "2026-12-17T10:00:03.500Z"}));
        assert_eq!(tool_duration_in(&v, &dir), Some(1500));
        // A call the log doesn't know, or a session without one.
        let other = hook(json!({"session_id": "5e55-1011", "tool_use_id": "nope"}));
        assert_eq!(tool_duration_in(&other, &dir), None);
        assert_eq!(
            tool_duration_in(&hook(json!({"session_id": "zzz"})), &dir),
            None
        );
        let _ = std::fs::remove_dir_all(dir);
    }

    #[test]
    fn a_patch_arrives_as_a_plain_string_and_names_its_files_absolutely() {
        // Seen in VS Code's Copilot agent: `Edit`, whose input is the patch itself.
        let folder = if cfg!(windows) {
            r"C:\Users\me\code\demo"
        } else {
            "/home/me/code/demo"
        };
        let patch = "*** Begin Patch\n*** Update File: src/math.js\n@@\n-old line\n+new line\n+another line\n*** End Patch";
        let v = payload(
            "PostToolUse",
            json!({"cwd": folder, "tool_name": "Edit", "tool_input": patch}),
        );
        let e = events(&v).remove(0);
        assert_eq!(e.meta.tool_name.as_deref(), Some("apply_patch"));
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(2), Some(1))
        );
        assert_eq!(e.meta.language.as_deref(), Some("JavaScript"));
        let rel = if cfg!(windows) {
            r"src\math.js"
        } else {
            "src/math.js"
        };
        let want = Path::new(folder).join(rel);
        assert_eq!(
            e.meta.entity_hash,
            Some(hasher().hash(&want.to_string_lossy()))
        );
        let input = translate(&v);
        let paths = crate::hook::edited_paths("apply_patch", input.tool_input.as_ref().unwrap());
        assert_eq!(paths, [want.to_string_lossy()]);
        // The camelCase form calls the same tool `apply_patch`.
        let camel = json!({"sessionId": "s", "cwd": folder, "toolName": "apply_patch", "toolArgs": patch,
            "toolResult": {"resultType": "success", "textResultForLlm": "x"}});
        assert_eq!(events(&camel)[0].meta.lines_added, Some(2));
        // No patch text in what is stored.
        assert!(!serde_json::to_string(&e).unwrap().contains("another line"));
    }

    #[test]
    fn copilot_counts_as_installed_by_its_folder_or_extension() {
        // Everything under a made-up home: this machine's own VS Code isn't looked at.
        let home = temp_dir("installed");
        let (cli, user) = (home.join(".copilot"), home.join("Code").join("User"));
        let check = || installed_in(&cli, &home, std::slice::from_ref(&user));
        assert!(!check());
        let extension = home.join(".vscode/extensions/github.copilot-chat-0.40.0");
        std::fs::create_dir_all(&extension).unwrap();
        assert!(check());
        std::fs::remove_dir_all(home.join(".vscode")).unwrap();
        // Another extension isn't Copilot.
        std::fs::create_dir_all(home.join(".vscode/extensions/ms-python.python-1.0")).unwrap();
        assert!(!check());
        std::fs::create_dir_all(user.join("globalStorage/github.copilot-chat")).unwrap();
        assert!(check());
        std::fs::remove_dir_all(&user).unwrap();
        std::fs::create_dir_all(&cli).unwrap();
        assert!(check());
        let _ = std::fs::remove_dir_all(home);
    }
}
