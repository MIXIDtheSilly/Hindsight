//! GitHub Copilot's agent: agent mode in VS Code, and the Copilot CLI.
//!
//! Both run the same hooks, from `~/.copilot/hooks/*.json` (installed by `connect`). Hooks
//! named in PascalCase (`UserPromptSubmit`, `PostToolUse`, ...) are sent Claude Code's
//! field names, so most of [`translate`] is renaming and tidying:
//!
//! | Copilot              | as                   | notes                                         |
//! | -------------------- | -------------------- | --------------------------------------------- |
//! | `UserPromptSubmit`   | `UserPromptSubmit`   | a subagent's prompt isn't yours               |
//! | `PostToolUse`        | `PostToolUse`        | tool names and inputs made Claude shaped      |
//! | `PostToolUseFailure` | `PostToolUseFailure` | the error is never read                       |
//! | `Stop`               | `Stop`               | not a subagent's; plus the turn's usage below |
//! | `SessionEnd`         | `Interrupt` on `abort` | the only sign of you stopping the agent     |
//!
//! If the runtime sends the camelCase form instead (`sessionId`, `toolName`, `toolArgs`...),
//! which has no event name, the event is told from the fields it has.
//!
//! **Model and tokens.** Copilot's hooks carry neither. VS Code saves each chat to
//! `workspaceStorage/<hash>/chatSessions/<session>.jsonl` as a log of changes to one JSON
//! document, and on `Stop` the daemon replays it, read-only, for the last request's model,
//! prompt and completion tokens and the length of the reply it showed. Each turn is
//! recognised by a keyed hash of the session and the request's start time, so a file VS Code
//! rewrites never counts a turn twice. The format is VS Code's own and may change; when a
//! file can't be found or read, the run just has no usage. The CLI keeps no such file.
//!
//! **Privacy:** as for the other agents. The prompt is read for a length and a keyed hash,
//! a tool call for its name, a keyed hash of one file path, line counts and the language.
//! A tool's result and its error are not fields of anything here, and of the chat file only
//! numbers, the model id and the length of the reply are kept.

use std::path::{Path, PathBuf};
use std::time::Duration;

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
            "sessionend" => Some("SessionEnd"),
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
    } else if !tool && has(&["reason"]) {
        "SessionEnd"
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

/// A tool call as Claude Code would send it. The file edits of VS Code (`replace_string_in_file`,
/// `create_file`, `insert_edit_into_file`, `multi_replace_string_in_file`, `apply_patch`) and of
/// the CLI (`edit`, `create`, `str_replace_editor`) become `Edit`, `Write`, `MultiEdit` and
/// `apply_patch`, which is what `hook` counts lines of. Any other tool keeps its name and
/// passes on only the file it names, if it names one.
///
/// A `multi_replace_string_in_file` that changes several files is credited to the first.
fn tool(name: &str, args: &Value, cwd: Option<&str>) -> (String, Value) {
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
        "apply_patch" => {
            let patch = args
                .as_str()
                .or_else(|| text(args, &["input", "command", "patch"]))
                .unwrap_or("");
            ("apply_patch".into(), json!({ "command": patch }))
        }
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
        // The one way Copilot says you stopped it.
        "SessionEnd" if input.agent_id.is_none() && text(v, &["reason"]) == Some("abort") => {
            "Interrupt"
        }
        _ => return HookInput::default(),
    };
    input.hook_event_name = Some(name.into());
    input
}

// ---- VS Code's saved chats ---------------------------------------------------------------

/// A chat file bigger than this is not read.
const MAX_SESSION_BYTES: u64 = 64 * 1024 * 1024;
/// A chat modified longer ago than this isn't the one a hook without a known session is
/// about.
const RECENT_SECS: u64 = 120;
/// Looks at the file this many times, 250 ms apart, for a turn VS Code hasn't finished saving.
const ATTEMPTS: u32 = 4;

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

fn percent_decode(s: &str) -> String {
    let b = s.as_bytes();
    let mut out = Vec::with_capacity(b.len());
    let mut i = 0;
    while i < b.len() {
        let hex = |c: u8| (c as char).to_digit(16);
        if b[i] == b'%' && i + 2 < b.len() && hex(b[i + 1]).is_some() && hex(b[i + 2]).is_some() {
            out.push((hex(b[i + 1]).unwrap_or(0) * 16 + hex(b[i + 2]).unwrap_or(0)) as u8);
            i += 3;
        } else {
            out.push(b[i]);
            i += 1;
        }
    }
    String::from_utf8_lossy(&out).into_owned()
}

/// A folder as compared between a `file:///c%3A/Users/me/proj` and `C:\Users\me\proj`.
fn same_folder_key(p: &str) -> String {
    let p = percent_decode(p.strip_prefix("file://").unwrap_or(p)).replace('\\', "/");
    let b = p.as_bytes();
    let p = if b.len() >= 3 && b[0] == b'/' && b[1].is_ascii_alphabetic() && b[2] == b':' {
        &p[1..]
    } else {
        &p[..]
    };
    p.trim_end_matches('/').to_ascii_lowercase()
}

fn chat_files(workspace: &Path) -> impl Iterator<Item = PathBuf> {
    std::fs::read_dir(workspace.join("chatSessions"))
        .into_iter()
        .flatten()
        .flatten()
        .map(|e| e.path())
        .filter(|p| p.extension().is_some_and(|x| x == "jsonl" || x == "json"))
}

/// The chat file of this session: named after it, in any workspace. If the session id isn't
/// the file's name, the file of the hook's folder that was saved in the last two minutes.
fn session_file(user_dirs: &[PathBuf], session: &str, cwd: Option<&str>) -> Option<PathBuf> {
    // A session id is a UUID: nothing else may name a path here.
    if session.is_empty()
        || !session
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '_'))
    {
        return None;
    }
    let workspaces: Vec<PathBuf> = user_dirs
        .iter()
        .filter_map(|u| std::fs::read_dir(u.join("workspaceStorage")).ok())
        .flat_map(|d| d.flatten().map(|e| e.path()))
        .take(5000)
        .collect();
    for w in &workspaces {
        for ext in ["jsonl", "json"] {
            let p = w.join("chatSessions").join(format!("{session}.{ext}"));
            if p.is_file() {
                return Some(p);
            }
        }
    }
    let want = same_folder_key(cwd?);
    let now = std::time::SystemTime::now();
    workspaces
        .iter()
        .filter(|w| {
            std::fs::read_to_string(w.join("workspace.json"))
                .ok()
                .and_then(|s| serde_json::from_str::<Value>(&s).ok())
                .and_then(|v| text(&v, &["folder"]).map(same_folder_key))
                .is_some_and(|f| f == want)
        })
        .flat_map(|w| chat_files(w))
        .filter_map(|p| {
            let age = now
                .duration_since(p.metadata().ok()?.modified().ok()?)
                .ok()?;
            (age.as_secs() <= RECENT_SECS).then_some((age, p))
        })
        .min_by_key(|(age, _)| *age)
        .map(|(_, p)| p)
}

/// Where in the document a change goes: object keys, and array indexes.
fn at_mut<'a>(root: &'a mut Value, path: &[Value]) -> Option<&'a mut Value> {
    let mut cur = root;
    for key in path {
        cur = match key {
            Value::String(s) => cur.get_mut(s.as_str())?,
            Value::Number(n) => cur.get_mut(usize::try_from(n.as_u64()?).ok()?)?,
            _ => return None,
        };
    }
    Some(cur)
}

/// Apply one line of VS Code's chat log: `{"kind": 1, "k": path, "v": value}` sets a value,
/// `{"kind": 2, "k": path, "v": [items], "i": n}` appends items to an array (after dropping
/// everything from item `n` on, when `i` is there), and `{"kind": 0, "v": whole}` is the
/// document to start from. False for a line that doesn't fit the document.
fn apply(root: &mut Option<Value>, line: &Value) -> bool {
    let kind = line.get("kind").and_then(Value::as_u64);
    let value = line.get("v").cloned();
    let path: &[Value] = line
        .get("k")
        .and_then(Value::as_array)
        .map(Vec::as_slice)
        .unwrap_or_default();
    let (Some(kind), Some(value)) = (kind, value) else {
        return false;
    };
    if kind == 0 {
        *root = Some(value);
        return true;
    }
    let Some(root) = root.as_mut() else {
        return false;
    };
    match kind {
        1 => {
            let Some((last, parent)) = path.split_last() else {
                *root = value;
                return true;
            };
            let Some(parent) = at_mut(root, parent) else {
                return false;
            };
            match (last, parent) {
                (Value::String(k), Value::Object(o)) => {
                    o.insert(k.clone(), value);
                    true
                }
                (Value::Number(n), Value::Array(a)) => match n.as_u64().map(|n| n as usize) {
                    Some(i) if i < a.len() => {
                        a[i] = value;
                        true
                    }
                    Some(i) if i == a.len() => {
                        a.push(value);
                        true
                    }
                    _ => false,
                },
                _ => false,
            }
        }
        2 => {
            let (Some(Value::Array(target)), Value::Array(items)) = (at_mut(root, path), value)
            else {
                return false;
            };
            if let Some(i) = line.get("i").and_then(Value::as_u64) {
                target.truncate(usize::try_from(i).unwrap_or(usize::MAX));
            }
            target.extend(items);
            true
        }
        _ => false,
    }
}

/// A chat file's document: the log replayed, a line that doesn't fit skipped, or the plain
/// JSON that older VS Codes wrote.
fn load(path: &Path) -> Option<Value> {
    if std::fs::metadata(path).ok()?.len() > MAX_SESSION_BYTES {
        return None;
    }
    let raw = std::fs::read(path).ok()?;
    let raw = String::from_utf8_lossy(&raw);
    if let Ok(whole) = serde_json::from_str::<Value>(&raw) {
        if whole.get("requests").is_some() {
            return Some(whole);
        }
    }
    let mut doc = None;
    for line in raw.lines().filter(|l| !l.trim().is_empty()) {
        if let Ok(v) = serde_json::from_str::<Value>(line) {
            apply(&mut doc, &v);
        }
    }
    doc
}

/// The last request of a chat, as far as Hindsight cares.
#[derive(Debug, PartialEq)]
struct Turn {
    /// When VS Code says the request began (unix ms): with the session, its identity.
    started: i64,
    /// It has finished: VS Code wrote when it completed.
    done: bool,
    model: Option<String>,
    input: u64,
    output: u64,
    reply_chars: u64,
}

/// A model id Hindsight stores: VS Code's `copilot/gpt-5` without the vendor, and only the
/// characters an event allows.
fn model_id(raw: &str) -> Option<String> {
    let id = raw.rsplit('/').next()?;
    let ok = !id.is_empty()
        && id.len() <= 64
        && id
            .chars()
            .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']'));
    ok.then(|| id.to_string())
}

fn last_turn(doc: &Value) -> Option<Turn> {
    let req = doc.get("requests")?.as_array()?.last()?;
    let n = |v: Option<&Value>| v.and_then(Value::as_u64);
    let meta = req.pointer("/result/metadata");
    let reply_chars = req
        .get("response")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        // Markdown the agent showed: no `kind`. Its thinking, tool calls and references have one.
        .filter(|i| i.get("kind").is_none())
        .filter_map(|i| i.get("value").and_then(Value::as_str))
        .map(|t| t.chars().count() as u64)
        .sum();
    Some(Turn {
        started: req.get("timestamp").and_then(Value::as_i64)?,
        done: req.pointer("/modelState/completedAt").is_some() || req.get("result").is_some(),
        model: meta
            .and_then(|m| text(m, &["resolvedModel"]))
            .or_else(|| text(req, &["modelId"]))
            .and_then(model_id),
        input: n(req.get("promptTokens"))
            .or_else(|| n(meta.and_then(|m| m.get("promptTokens"))))
            .unwrap_or(0),
        output: n(req.get("completionTokens"))
            .or_else(|| n(meta.and_then(|m| m.get("outputTokens"))))
            .unwrap_or(0),
        reply_chars,
    })
}

/// What the run that just stopped used, from the chat VS Code saved. Nothing if the session
/// has no file (the CLI's, or a VS Code that stores chats elsewhere), the turn isn't saved
/// as finished yet, or it was counted already.
pub fn run_usage(db: &Db, hasher: &Hasher, input: &HookInput) -> Option<ReportedUsage> {
    let home = directories::BaseDirs::new()?.home_dir().to_path_buf();
    run_usage_in(db, hasher, input, &vscode_user_dirs(&home), ATTEMPTS)
}

fn run_usage_in(
    db: &Db,
    hasher: &Hasher,
    input: &HookInput,
    user_dirs: &[PathBuf],
    attempts: u32,
) -> Option<ReportedUsage> {
    let session = input.session_id.as_deref()?;
    let file = session_file(user_dirs, session, input.cwd.as_deref())?;
    let mut turn = None;
    for attempt in 0..attempts {
        turn = load(&file).and_then(|d| last_turn(&d)).filter(|t| t.done);
        if turn.is_some() || attempt + 1 == attempts {
            break;
        }
        // The hook can run a moment before VS Code has written the end of the turn.
        std::thread::sleep(Duration::from_millis(250));
    }
    let turn = turn?;
    let key = format!("copilot_turn:{}", hasher.hash(session));
    let id = hasher.hash(&format!("{session}\0{}", turn.started));
    if db.kv_get(&key).ok()?.as_deref() == Some(id.as_str()) {
        return None;
    }
    db.kv_set(&key, &id).ok()?;
    Some(ReportedUsage {
        model: turn.model,
        reply_chars: Some(turn.reply_chars),
        input: turn.input,
        output: turn.output,
        cache_read: 0,
        cache_write: 0,
    })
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
    fn only_an_abort_ends_the_session_as_an_interrupt() {
        let e = events(&payload("SessionEnd", json!({"reason": "abort"})));
        assert_eq!(kinds(&e), [EventKind::AgentRunFinished]);
        assert_eq!(e[0].meta.interrupts, Some(1));
        for reason in ["complete", "user_exit", "error", "timeout"] {
            assert!(
                events(&payload("SessionEnd", json!({"reason": reason}))).is_empty(),
                "{reason}"
            );
        }
    }

    // ---- VS Code's saved chats, as a log of changes ----

    /// What VS Code wrote for one agent turn, with placeholder text.
    fn log(done: bool) -> String {
        let mut lines = vec![
            json!({"kind": 0, "v": {"version": 3, "sessionId": "5e55-1011", "requests": []}}),
            json!({"kind": 1, "k": ["inputState", "inputText"], "v": "never read"}),
            json!({"kind": 2, "k": ["requests"], "v": [{
                "requestId": "r1", "timestamp": 1799999000000_i64, "modelId": "copilot/claude-sonnet-5-5",
                "message": {"text": "PROMPT-SECRET"}, "response": [{"kind": "mcpServersStarting"}]}]}),
            json!({"kind": 2, "k": ["requests", 0, "response"], "v": [
                {"kind": "thinking", "value": "THINKING-SECRET", "id": "t"},
                {"value": "Hello ", "supportHtml": false},
                {"kind": "toolInvocationSerialized", "toolId": "copilot_readFile", "isComplete": false}]}),
            // The tool call finished: its item is replaced, and the reply goes on.
            json!({"kind": 2, "k": ["requests", 0, "response"], "i": 3, "v": [
                {"kind": "toolInvocationSerialized", "toolId": "copilot_readFile", "isComplete": true},
                {"value": "world", "supportHtml": false}]}),
        ];
        if done {
            lines.extend([
                json!({"kind": 1, "k": ["requests", 0, "result"], "v": {"metadata": {
                    "resolvedModel": "claude-sonnet-5-5-20261101", "promptTokens": 111, "outputTokens": 22,
                    "renderedUserMessage": [{"text": "RENDERED-SECRET"}]}}}),
                json!({"kind": 1, "k": ["requests", 0, "promptTokens"], "v": 1234}),
                json!({"kind": 1, "k": ["requests", 0, "completionTokens"], "v": 56}),
                json!({"kind": 1, "k": ["requests", 0, "modelState"], "v": {"value": 1, "completedAt": 1799999009000_i64}}),
            ]);
        }
        lines.iter().map(|l| l.to_string() + "\n").collect()
    }

    fn doc(text: &str) -> Value {
        let mut doc = None;
        for line in text.lines() {
            apply(&mut doc, &serde_json::from_str(line).unwrap());
        }
        doc.unwrap()
    }

    #[test]
    fn a_chat_log_replays_into_the_turns_usage() {
        let t = last_turn(&doc(&log(true))).unwrap();
        assert_eq!(
            t,
            Turn {
                started: 1799999000000,
                done: true,
                model: Some("claude-sonnet-5-5-20261101".into()),
                input: 1234,
                output: 56,
                // "Hello " and "world": not the thinking, and the replaced tool item once.
                reply_chars: 11,
            }
        );
        let unfinished = last_turn(&doc(&log(false))).unwrap();
        assert!(!unfinished.done);
        // The model falls back to the request's, without the vendor.
        let mut d = doc(&log(true));
        d["requests"][0]["result"] = json!({"metadata": {}});
        assert_eq!(
            last_turn(&d).unwrap().model.as_deref(),
            Some("claude-sonnet-5-5")
        );
        d["requests"][0]["modelId"] = json!("copilot/bad model!");
        assert_eq!(last_turn(&d).unwrap().model, None);
    }

    #[test]
    fn a_line_that_does_not_fit_is_skipped() {
        let mut text = log(true);
        text.push_str("not json at all\n");
        text.push_str("{\"kind\": 1, \"k\": [\"requests\", 7, \"x\"], \"v\": 1}\n");
        text.push_str("{\"kind\": 9, \"v\": 1}\n{\"kind\": 2, \"k\": [\"nope\"], \"v\": [1]}\n");
        let dir = temp_dir("skip");
        let f = dir.join("c.jsonl");
        std::fs::write(&f, text).unwrap();
        assert_eq!(last_turn(&load(&f).unwrap()).unwrap().output, 56);
        // An empty or unreadable file is no usage, not an error.
        std::fs::write(&f, "").unwrap();
        assert!(load(&f).is_none());
        assert!(load(&dir.join("missing.jsonl")).is_none());
        // Older VS Codes wrote the document whole.
        std::fs::write(&f, doc(&log(true)).to_string()).unwrap();
        assert_eq!(last_turn(&load(&f).unwrap()).unwrap().input, 1234);
        let _ = std::fs::remove_dir_all(dir);
    }

    fn temp_dir(name: &str) -> PathBuf {
        let d =
            std::env::temp_dir().join(format!("hindsight-copilot-{name}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&d).unwrap();
        d
    }

    /// `User/workspaceStorage/<hash>/chatSessions/<file>` with a `workspace.json`.
    fn vscode(user: &Path, file: &str, contents: &str) {
        let w = user.join("workspaceStorage").join("0123abcd");
        std::fs::create_dir_all(w.join("chatSessions")).unwrap();
        std::fs::write(w.join("chatSessions").join(file), contents).unwrap();
        std::fs::write(
            w.join("workspace.json"),
            r#"{"folder": "file:///home/me/code/demo"}"#,
        )
        .unwrap();
    }

    fn stop() -> HookInput {
        translate(&payload("Stop", json!({"stop_reason": "end_turn"})))
    }

    #[test]
    fn stop_takes_the_turns_usage_from_the_saved_chat_once() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let user = temp_dir("usage");
        vscode(&user, "5e55-1011.jsonl", &log(true));
        let dirs = [user.clone()];
        let u = run_usage_in(&db, &h, &stop(), &dirs, 1).unwrap();
        assert_eq!((u.input, u.output, u.reply_chars), (1234, 56, Some(11)));
        assert_eq!(u.model.as_deref(), Some("claude-sonnet-5-5-20261101"));
        // The same turn again (a second Stop, or the file rewritten): not counted twice.
        assert!(run_usage_in(&db, &h, &stop(), &dirs, 1).is_none());

        // The usage lands on the finished run.
        let mut input = stop();
        input.agent_usage = Some(u);
        let mut e = crate::hook::map_hook(&input, Source::copilot(), chrono::Utc::now(), &h);
        let usage = input.agent_usage.as_ref().unwrap();
        crate::attach_usage(&mut e[0], &usage.tokens(), usage.model.clone());
        crate::attach_reply(&mut e[0], usage.reply_chars.unwrap());
        assert!(e[0].check_text().is_ok());
        assert_eq!(
            (e[0].meta.output_tokens, e[0].meta.reply_len),
            (Some(56), Some(11))
        );
        let stored = serde_json::to_string(&e).unwrap();
        for secret in [
            "PROMPT-SECRET",
            "THINKING-SECRET",
            "RENDERED-SECRET",
            "never read",
            "Hello",
        ] {
            assert!(!stored.contains(secret), "{secret}");
        }

        // A new turn in the same session is counted.
        let mut next = log(true);
        next = next.replace("1799999000000", "1799999100000");
        std::fs::write(
            user.join("workspaceStorage/0123abcd/chatSessions/5e55-1011.jsonl"),
            next,
        )
        .unwrap();
        assert!(run_usage_in(&db, &h, &stop(), &dirs, 1).is_some());
        let _ = std::fs::remove_dir_all(user);
    }

    #[test]
    fn an_unfinished_turn_or_a_session_without_a_file_has_no_usage() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let user = temp_dir("nousage");
        vscode(&user, "5e55-1011.jsonl", &log(false));
        assert!(run_usage_in(&db, &h, &stop(), std::slice::from_ref(&user), 1).is_none());
        // Another session's chat, with a session id that could name a path.
        let mut other = stop();
        other.session_id = Some("../../etc".into());
        assert!(run_usage_in(&db, &h, &other, std::slice::from_ref(&user), 1).is_none());
        other.session_id = Some("nobody".into());
        assert!(run_usage_in(&db, &h, &other, std::slice::from_ref(&user), 1).is_none());
        assert!(run_usage_in(&db, &h, &stop(), &[], 1).is_none());
        let _ = std::fs::remove_dir_all(user);
    }

    #[test]
    fn a_session_id_that_is_not_the_files_name_falls_back_to_the_folders_latest_chat() {
        let (db, h) = (Db::open_in_memory().unwrap(), hasher());
        let user = temp_dir("fallback");
        vscode(&user, "other-name.jsonl", &log(true));
        let mut input = stop();
        input.cwd = Some("/home/me/code/demo/".into());
        assert!(run_usage_in(&db, &h, &input, std::slice::from_ref(&user), 1).is_some());
        // Another folder's chats are not this one's.
        input.session_id = Some("again".into());
        input.cwd = Some("/home/me/code/elsewhere".into());
        assert!(run_usage_in(&db, &h, &input, std::slice::from_ref(&user), 1).is_none());
        let _ = std::fs::remove_dir_all(user);
    }

    #[test]
    fn folders_compare_however_they_are_written() {
        assert_eq!(
            same_folder_key("file:///c%3A/Users/Me/My%20Proj"),
            same_folder_key(r"C:\Users\me\my proj\")
        );
        assert_eq!(same_folder_key("/home/me/x"), "/home/me/x");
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
