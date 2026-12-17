//! Gemini CLI, through the hooks in `settings.json` (installed by `connect`).
//!
//! Gemini CLI's hooks are close to Claude Code's, with their own names: `BeforeAgent` is a
//! prompt (`prompt`), `BeforeTool` and `AfterTool` bracket a tool call (`tool_name`,
//! `tool_input`, and on `AfterTool` a `tool_response` that carries an `error` if the call
//! failed), and `AfterAgent` ends the run (`prompt_response` is its last message). Every
//! payload has `session_id`, `cwd`, `transcript_path`, `hook_event_name` and `timestamp`.
//! [`translate`] turns them into a [`HookInput`], and `hook::map_hook` does the rest.
//!
//! What the payloads don't say, this module finds out:
//!
//! * **Tool durations.** `AfterTool` has no duration, so `BeforeTool` leaves its time in the
//!   key-value table and `AfterTool` takes it back.
//! * **Tokens and the model.** Every model request's usage is written to the session's chat
//!   file (`transcript_path`, JSONL, or one JSON document in older versions). The hook of a
//!   finished run sums the messages after the last prompt: [`run_usage`].
//! * **Headless runs.** `gemini -p "..."` runs the same hooks, and nothing in the payload or
//!   the hook's environment says so. The process that runs the hook has the answer in its
//!   command line, so the first prompt of a session looks for `-p` / `--prompt` on the
//!   `gemini` process above it ([`launch_is_headless`]), and the verdict is kept for the
//!   session. A headless run's prompts come from a script, so they start runs but aren't
//!   prompts. A prompt piped in on stdin (`echo hi | gemini`) leaves no trace in the command
//!   line, and counts as typed.
//! * **Subagents.** Their sessions live one folder deeper, and the prompt is the agent's own.
//!
//! **Privacy:** the prompt, file paths, file contents and tool output are read only for a
//! length, a line count or a keyed hash. A failed call's `error` is only checked for being
//! there. From the chat file only token counts, the model id and message lengths are read,
//! and from its first line whether it's a subagent's. Nothing else is kept.

use std::io::{BufRead, BufReader, Read};
use std::path::Path;

use anyhow::Result;
use chrono::{DateTime, Utc};
use hindsight_core::pricing::Tokens;
use hindsight_core::privacy::Hasher;
use serde_json::Value;

use crate::db::Db;
use crate::hook::{HookInput, ReportedUsage};

/// The hook events that are recorded. Everything else Gemini CLI can fire is left alone,
/// and the hooks file doesn't ask for it.
const WANTED: [&str; 4] = ["BeforeAgent", "BeforeTool", "AfterTool", "AfterAgent"];

/// Most bytes of a chat file read in one go; a longer one is read from its end.
const MAX_CHAT_READ: u64 = 64 * 1024 * 1024;

/// Most bytes read for a chat file's first line (its metadata).
const MAX_FIRST_LINE: u64 = 1024 * 1024;

/// How long the process lookup for [`launch_is_headless`] may take (Windows and macOS run a
/// program for it). The hook must never hold Gemini CLI up for long.
#[cfg(any(windows, target_os = "macos"))]
const PROBE_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(4);

/// Whether this hook payload is one we record.
pub fn wanted(v: &Value) -> bool {
    v.get("hook_event_name")
        .and_then(Value::as_str)
        .is_some_and(|e| WANTED.contains(&e))
}

/// The tools whose input names a file of yours. For the others `path` could be anything (an
/// internal docs page, a directory), so their inputs are dropped.
fn is_file_tool(tool: &str) -> bool {
    matches!(tool, "read_file" | "write_file" | "replace")
}

/// A Gemini CLI hook payload as the common [`HookInput`], with the name of the event in
/// Claude Code's words. Only the fields `map_hook` reads are taken.
pub fn translate(v: &Value) -> HookInput {
    let text = |key: &str| v.get(key).and_then(Value::as_str);
    let tool = text("tool_name").unwrap_or_default();
    let event = match text("hook_event_name") {
        Some("BeforeAgent") => "UserPromptSubmit",
        Some("AfterAgent") => "Stop",
        Some("AfterTool")
            if v.pointer("/tool_response/error")
                .is_some_and(|e| !e.is_null()) =>
        {
            "PostToolUseFailure"
        }
        Some("AfterTool") => "PostToolUse",
        // `BeforeTool` only starts a clock (see `annotate`), and maps to no event.
        Some(other) => other,
        None => "",
    };
    let tool_input = is_file_tool(tool)
        .then(|| v.get("tool_input").cloned())
        .flatten()
        .map(|mut input| {
            // Older versions called a file's path `absolute_path`.
            if input.get("file_path").is_none() {
                if let Some(p) = input.get("absolute_path").cloned() {
                    input["file_path"] = p;
                }
            }
            input
        });
    HookInput {
        hook_event_name: Some(event.to_string()),
        session_id: text("session_id").map(str::to_string),
        cwd: text("cwd").map(str::to_string),
        prompt: (event == "UserPromptSubmit")
            .then(|| text("prompt").map(str::to_string))
            .flatten(),
        tool_name: (!tool.is_empty()).then(|| tool.to_string()),
        tool_input,
        // The chat file is read by `annotate`, not by the Claude Code code in `emit`.
        transcript_path: None,
        last_message_chars: text("prompt_response").map(|t| t.chars().count() as u64),
        ..HookInput::default()
    }
}

fn payload_time(v: &Value) -> Option<DateTime<Utc>> {
    v.get("timestamp")
        .and_then(Value::as_str)
        .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
        .map(|t| t.with_timezone(&Utc))
}

/// The key a tool call's start time is kept under: its session, the tool and a hash of its
/// arguments, which `BeforeTool` and `AfterTool` both carry.
fn tool_key(session: &str, hasher: &Hasher, v: &Value) -> String {
    let tool = v.get("tool_name").and_then(Value::as_str).unwrap_or("");
    let args = v
        .get("tool_input")
        .map(Value::to_string)
        .unwrap_or_default();
    format!(
        "gemini_tool:{session}:{tool}:{}",
        hasher.hash(&format!("args\0{args}"))
    )
}

fn session_prefix(session: &str) -> String {
    format!("gemini_tool:{session}:")
}

/// What `emit` can't get from the payload alone, put on `input`: how long a tool call took,
/// whether a prompt was typed, and a finished run's tokens and reply length.
pub fn annotate(
    db: &Db,
    hasher: &Hasher,
    v: &Value,
    input: &mut HookInput,
    now: DateTime<Utc>,
) -> Result<()> {
    let Some(session_id) = input.session_id.as_deref() else {
        return Ok(());
    };
    let session = hasher.hash(session_id);
    let at = payload_time(v).unwrap_or(now);
    let transcript = v
        .get("transcript_path")
        .and_then(Value::as_str)
        .filter(|p| !p.is_empty())
        .map(Path::new);
    match v.get("hook_event_name").and_then(Value::as_str) {
        Some("BeforeTool") => {
            db.kv_set_ms(&tool_key(&session, hasher, v), at)?;
        }
        Some("AfterTool") => {
            let key = tool_key(&session, hasher, v);
            if let Some(start) = db.kv_get_ms(&key)? {
                db.kv_delete(&key)?;
                let ms = (at - start).num_milliseconds();
                input.duration_ms = u64::try_from(ms).ok();
            }
        }
        Some("BeforeAgent") => {
            // A subagent's prompt is the agent's own, and costs no process lookup to see.
            input.headless =
                transcript.is_some_and(is_subagent) || is_headless_session(db, &session)?;
        }
        Some("AfterAgent") => {
            // A tool call that never finished (you stopped it) leaves its start behind.
            db.kv_take_prefix(&session_prefix(&session))?;
            let usage = transcript.and_then(|p| run_usage(p).ok());
            input.agent_usage = Some(match usage {
                Some(u) => ReportedUsage {
                    model: u.model,
                    reply_chars: Some(u.reply_chars)
                        .filter(|c| *c > 0)
                        .or(input.last_message_chars),
                    input: u.tokens.input,
                    output: u.tokens.output,
                    cache_read: u.tokens.cache_read,
                    cache_write: u.tokens.cache_write,
                },
                None => ReportedUsage {
                    reply_chars: input.last_message_chars,
                    ..ReportedUsage::default()
                },
            });
        }
        _ => {}
    }
    Ok(())
}

/// Whether this session was started headless: looked up once, on its first prompt, and kept.
/// A lookup that finds nothing counts as attended.
fn is_headless_session(db: &Db, session: &str) -> Result<bool> {
    let key = format!("gemini_headless:{session}");
    if let Some(known) = db.kv_get(&key)? {
        return Ok(known == "1");
    }
    let headless = launch_is_headless().unwrap_or(false);
    db.kv_set(&key, if headless { "1" } else { "0" })?;
    Ok(headless)
}

// ---- headless -----------------------------------------------------------------------------

/// Whether the `gemini` process that runs this hook was started with a prompt on its command
/// line, which makes it headless. `None` when the process can't be found.
fn launch_is_headless() -> Option<bool> {
    headless_from_chain(&ancestors())
}

/// The command lines of this process's ancestors, nearest first, as lists of arguments.
fn headless_from_chain(chain: &[Vec<String>]) -> Option<bool> {
    chain
        .iter()
        .find(|args| is_gemini_process(args))
        .map(|args| args_are_headless(args))
}

/// Whether `args` is a `gemini` process: something on its command line is named `gemini`
/// (the script, `@google/gemini-cli`, `gemini.exe`), and it isn't us, the hook's shell, or
/// the probe that looks for it.
fn is_gemini_process(args: &[String]) -> bool {
    let line = args.join(" ").to_ascii_lowercase();
    line.contains("gemini") && !line.contains("hindsight") && !line.contains("win32_process")
}

/// Whether a `gemini` command line says headless: `-p` or `--prompt`. `-i` / `--prompt-interactive`
/// runs a prompt and stays interactive, and `--experimental-acp` is an editor (Zed) driving
/// Gemini CLI for you to type into, so those aren't.
fn args_are_headless(args: &[String]) -> bool {
    let start = args
        .iter()
        .position(|a| a.to_ascii_lowercase().contains("gemini"))
        .map_or(0, |i| i + 1);
    let mut headless = false;
    for arg in &args[start..] {
        match arg.as_str() {
            "--" => break,
            "-i" | "--prompt-interactive" | "--experimental-acp" | "--acp" => return false,
            "-p" | "--prompt" => headless = true,
            a if a.starts_with("--prompt=") || a.starts_with("-p=") => headless = true,
            a if a.starts_with("--prompt-interactive=") || a.starts_with("-i=") => return false,
            _ => {}
        }
    }
    headless
}

/// Split a command line the way a shell would: spaces separate arguments, quotes group them.
/// Windows and macOS give a process's command line as one string.
#[cfg(any(windows, target_os = "macos", test))]
fn split_command_line(line: &str) -> Vec<String> {
    let (mut args, mut cur, mut quote, mut any) = (Vec::new(), String::new(), None, false);
    for c in line.chars() {
        match (c, quote) {
            ('"' | '\'', None) => (quote, any) = (Some(c), true),
            (q, Some(open)) if q == open => quote = None,
            (c, None) if c.is_whitespace() => {
                if std::mem::take(&mut any) {
                    args.push(std::mem::take(&mut cur));
                }
            }
            (c, _) => {
                cur.push(c);
                any = true;
            }
        }
    }
    if any {
        args.push(cur);
    }
    args
}

#[cfg(target_os = "linux")]
fn ancestors() -> Vec<Vec<String>> {
    fn parent(pid: u32) -> Option<u32> {
        let stat = std::fs::read_to_string(format!("/proc/{pid}/stat")).ok()?;
        // `pid (comm) state ppid ...`, and the name can hold spaces and parentheses.
        stat.rsplit_once(')')?
            .1
            .split_whitespace()
            .nth(1)?
            .parse()
            .ok()
    }
    let mut chain = Vec::new();
    let mut pid = std::process::id();
    for _ in 0..12 {
        let Some(up) = parent(pid).filter(|p| *p > 1) else {
            break;
        };
        if let Ok(raw) = std::fs::read(format!("/proc/{up}/cmdline")) {
            chain.push(
                raw.split(|b| *b == 0)
                    .filter(|a| !a.is_empty())
                    .map(|a| String::from_utf8_lossy(a).into_owned())
                    .collect(),
            );
        }
        pid = up;
    }
    chain
}

#[cfg(target_os = "macos")]
fn ancestors() -> Vec<Vec<String>> {
    let mut chain = Vec::new();
    let mut pid = std::process::id();
    for _ in 0..12 {
        let mut cmd = std::process::Command::new("ps");
        cmd.args([
            "-ww",
            "-o",
            "ppid=",
            "-o",
            "command=",
            "-p",
            &pid.to_string(),
        ]);
        let Some(out) = run_probe(cmd) else { break };
        let line = out.trim();
        let Some((ppid, command)) = line.split_once(char::is_whitespace) else {
            break;
        };
        let Some(up) = ppid.parse::<u32>().ok().filter(|p| *p > 1) else {
            break;
        };
        // This line is `pid`'s own; what we want is its parent's, found on the next turn.
        if pid != std::process::id() {
            chain.push(split_command_line(command.trim()));
        }
        pid = up;
    }
    chain
}

#[cfg(windows)]
fn ancestors() -> Vec<Vec<String>> {
    use std::os::windows::process::CommandExt;
    // Walks up from the probe itself, one command line per line. `CommandLine` is only
    // readable through CIM; the probe and the hook's own shell are skipped by name.
    const SCRIPT: &str = "$p=$PID;for($i=0;$i -lt 10;$i++){\
        $c=Get-CimInstance Win32_Process -Filter \"ProcessId=$p\" -ErrorAction SilentlyContinue;\
        if(-not $c){break};if($c.CommandLine){[Console]::Out.WriteLine($c.CommandLine)};\
        $p=$c.ParentProcessId}";
    const CREATE_NO_WINDOW: u32 = 0x0800_0000;
    let mut cmd = std::process::Command::new("powershell.exe");
    cmd.args(["-NoProfile", "-NonInteractive", "-Command", SCRIPT])
        .creation_flags(CREATE_NO_WINDOW);
    run_probe(cmd)
        .map(|out| {
            out.lines()
                .filter(|l| !l.trim().is_empty())
                .map(split_command_line)
                .collect()
        })
        .unwrap_or_default()
}

#[cfg(not(any(target_os = "linux", target_os = "macos", windows)))]
fn ancestors() -> Vec<Vec<String>> {
    Vec::new()
}

/// Run a short program and return what it printed, or `None` if it failed or took longer
/// than [`PROBE_TIMEOUT`].
#[cfg(any(windows, target_os = "macos"))]
fn run_probe(mut cmd: std::process::Command) -> Option<String> {
    use std::process::Stdio;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .ok()?;
    let deadline = std::time::Instant::now() + PROBE_TIMEOUT;
    loop {
        match child.try_wait() {
            Ok(Some(status)) if status.success() => break,
            Ok(Some(_)) | Err(_) => return None,
            Ok(None) if std::time::Instant::now() >= deadline => {
                let _ = child.kill();
                let _ = child.wait();
                return None;
            }
            Ok(None) => std::thread::sleep(std::time::Duration::from_millis(15)),
        }
    }
    let mut out = String::new();
    child.stdout.take()?.read_to_string(&mut out).ok()?;
    Some(out)
}

// ---- subagents ----------------------------------------------------------------------------

/// Whether a chat file is a subagent's. Gemini CLI nests those one folder deeper
/// (`chats/<parent session>/<id>.jsonl`) and marks them `"kind": "subagent"` in the first line.
fn is_subagent(path: &Path) -> bool {
    fn name(p: Option<&Path>) -> Option<&str> {
        p?.file_name()?.to_str()
    }
    let parent = path.parent();
    if name(parent) != Some("chats") && name(parent.and_then(Path::parent)) == Some("chats") {
        return true;
    }
    let Ok(file) = std::fs::File::open(path) else {
        return false;
    };
    let mut first = Vec::new();
    if BufRead::read_until(
        &mut BufReader::new(file.take(MAX_FIRST_LINE)),
        b'\n',
        &mut first,
    )
    .is_err()
    {
        return false;
    }
    serde_json::from_slice::<Value>(&first)
        .is_ok_and(|v| v.get("kind").and_then(Value::as_str) == Some("subagent"))
}

// ---- the chat file ------------------------------------------------------------------------

/// What a run used and showed, from the chat file.
#[derive(Debug, Default, PartialEq)]
pub struct RunUsage {
    pub tokens: Tokens,
    pub model: Option<String>,
    /// Characters of text the agent wrote in its replies.
    pub reply_chars: u64,
}

/// One message of a chat, reduced to what's counted.
#[derive(Debug, Default)]
struct Message {
    id: String,
    user: bool,
    tokens: Option<Tokens>,
    model: Option<String>,
    chars: u64,
}

/// The tokens one model request used, from a message's `tokens`. Gemini counts cached input
/// inside `input`, and reasoning (`thoughts`) apart from `output`, while [`Tokens::input`]
/// excludes cache reads and [`Tokens::output`] includes reasoning, as it's billed. Tool-use
/// prompt tokens (Google Search and the like) are more input.
fn usage(v: &Value) -> Tokens {
    let n = |key: &str| v.get(key).and_then(Value::as_u64).unwrap_or(0);
    let cached = n("cached");
    Tokens {
        input: n("input").saturating_sub(cached) + n("tool"),
        output: n("output") + n("thoughts"),
        cache_read: cached,
        cache_write: 0,
    }
}

/// Characters of text in a message's `content`: a string, or parts with `text`.
fn content_chars(v: &Value) -> u64 {
    match v.get("content") {
        Some(Value::String(s)) => s.chars().count() as u64,
        Some(Value::Array(parts)) => parts
            .iter()
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .map(|t| t.chars().count() as u64)
            .sum(),
        _ => 0,
    }
}

/// A `user` message that isn't a prompt: Gemini CLI records a tool's result (a
/// `functionResponse` part) as one, right after the model message that asked for it, and
/// opens every session with a `<session_context>` note.
fn is_not_a_prompt(content: Option<&Value>) -> bool {
    match content {
        Some(Value::Array(parts)) => parts.iter().any(|p| {
            p.get("functionResponse").is_some()
                || p.get("text")
                    .and_then(Value::as_str)
                    .is_some_and(|t| t.starts_with("<session_context>"))
        }),
        Some(Value::String(t)) => t.starts_with("<session_context>"),
        _ => false,
    }
}

fn message(v: &Value) -> Option<Message> {
    let id = v.get("id")?.as_str()?.to_string();
    let user = match v.get("type")?.as_str()? {
        "user" if is_not_a_prompt(v.get("content")) => return None,
        "user" => true,
        "gemini" => false,
        _ => return None,
    };
    Some(Message {
        id,
        user,
        tokens: v.get("tokens").filter(|t| t.is_object()).map(usage),
        model: v.get("model").and_then(Value::as_str).map(str::to_string),
        chars: if user { 0 } else { content_chars(v) },
    })
}

/// The messages of a chat file, in order. A JSONL file holds one record per line: the
/// session's metadata, a record per message (written again, whole, when it changes, so the
/// last one of an id is the one that counts), patches, and `$rewindTo` marks that drop a
/// message and everything after it. Older versions wrote a single JSON document.
fn messages(bytes: &[u8]) -> Vec<Message> {
    let mut out: Vec<Message> = Vec::new();
    for line in bytes.split(|b| *b == b'\n') {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if let Some(id) = v.get("$rewindTo").and_then(Value::as_str) {
            match out.iter().position(|m| m.id == id) {
                Some(at) => out.truncate(at),
                None => out.clear(),
            }
        } else if let Some(m) = message(&v) {
            match out.iter().position(|o| o.id == m.id) {
                Some(at) => out[at] = m,
                None => out.push(m),
            }
        }
    }
    if out.is_empty() {
        if let Ok(v) = serde_json::from_slice::<Value>(bytes) {
            out = v
                .get("messages")
                .and_then(Value::as_array)
                .into_iter()
                .flatten()
                .filter_map(message)
                .collect();
        }
    }
    out
}

/// The run that just ended: what the model answered since the last prompt.
fn parse_run(bytes: &[u8]) -> RunUsage {
    let all = messages(bytes);
    let since = all.iter().rposition(|m| m.user).map_or(0, |i| i + 1);
    let mut run = RunUsage::default();
    for m in &all[since..] {
        if let Some(t) = &m.tokens {
            run.tokens.add(t);
        }
        if m.model.is_some() {
            run.model.clone_from(&m.model);
        }
        run.reply_chars += m.chars;
    }
    run
}

/// Tokens, model and reply length of the run that just ended, read from the chat file.
pub fn run_usage(path: &Path) -> std::io::Result<RunUsage> {
    use std::io::{Seek, SeekFrom};
    let mut file = std::fs::File::open(path)?;
    let len = file.metadata()?.len();
    let start = len.saturating_sub(MAX_CHAT_READ);
    file.seek(SeekFrom::Start(start))?;
    let mut bytes = Vec::new();
    file.take(MAX_CHAT_READ).read_to_end(&mut bytes)?;
    if start > 0 {
        // Cut in the middle of a line: begin at the next one.
        let first = bytes.iter().position(|b| *b == b'\n').map_or(0, |i| i + 1);
        bytes.drain(..first);
    }
    Ok(parse_run(&bytes))
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::Duration;
    use hindsight_core::{EventKind, Source};
    use serde_json::json;

    fn hasher() -> Hasher {
        Hasher::new([9; 32])
    }

    fn payload(event: &str, extra: Value) -> Value {
        let mut v = json!({
            "session_id": "7f1c-secret-session",
            "transcript_path": "",
            "cwd": "/home/me/proj",
            "hook_event_name": event,
            "timestamp": "2026-12-17T10:00:00.000Z"
        });
        for (k, val) in extra.as_object().unwrap() {
            v[k] = val.clone();
        }
        v
    }

    /// What `emit` does with a payload, without the database: the events it would store.
    fn events(v: &Value, headless: bool) -> Vec<hindsight_core::Event> {
        let mut input = translate(v);
        input.headless = headless;
        crate::hook::map_hook(&input, Source::gemini_cli(), Utc::now(), &hasher())
    }

    fn args(line: &str) -> Vec<String> {
        split_command_line(line)
    }

    #[test]
    fn only_the_events_we_use_are_recorded() {
        for e in WANTED {
            assert!(wanted(&json!({"hook_event_name": e})), "{e}");
        }
        for e in [
            "SessionStart",
            "SessionEnd",
            "AfterModel",
            "BeforeModel",
            "Notification",
        ] {
            assert!(!wanted(&json!({"hook_event_name": e})), "{e}");
        }
        assert!(!wanted(&json!({})));
    }

    #[test]
    fn a_prompts_text_never_reaches_the_stored_event() {
        let secret = "refactor secret_function() in /home/me/private/keys.rs";
        let v = payload("BeforeAgent", json!({ "prompt": secret }));
        let events = events(&v, false);
        let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
        assert_eq!(
            kinds,
            [EventKind::PromptSubmitted, EventKind::AgentRunStarted]
        );
        assert_eq!(events[0].meta.text_len, Some(secret.chars().count() as u32));
        assert!(events[0].meta.content_hash.is_some());
        assert_eq!(events[0].source, Source::gemini_cli());
        assert_eq!(events[0].project.as_deref(), Some("proj"));
        let stored = serde_json::to_string(&events).unwrap();
        for leak in [
            "secret_function",
            "private",
            "keys.rs",
            "7f1c-secret-session",
        ] {
            assert!(!stored.contains(leak), "{leak} leaked: {stored}");
        }
        for e in &events {
            assert_eq!(e.check_text(), Ok(()));
        }
    }

    #[test]
    fn a_headless_runs_prompts_start_runs_but_are_not_prompts() {
        let v = payload("BeforeAgent", json!({ "prompt": "fix the build" }));
        let kinds: Vec<_> = events(&v, true).iter().map(|e| e.kind).collect();
        assert_eq!(kinds, [EventKind::AgentRunStarted]);
    }

    #[test]
    fn the_session_verdict_is_kept_and_a_subagent_is_never_typed() {
        let db = Db::open_in_memory().unwrap();
        let h = db.hasher().unwrap();
        let now = Utc::now();
        let mut input = translate(&payload("BeforeAgent", json!({"prompt": "hi"})));
        // Pretend the lookup found a headless `gemini -p`.
        let session = h.hash("7f1c-secret-session");
        db.kv_set(&format!("gemini_headless:{session}"), "1")
            .unwrap();
        let v = payload("BeforeAgent", json!({"prompt": "hi"}));
        annotate(&db, &h, &v, &mut input, now).unwrap();
        assert!(input.headless);

        // A subagent's chat file is one folder deeper, whatever the session's verdict.
        let dir = std::env::temp_dir().join(format!("hindsight-gemini-{}", uuid::Uuid::now_v7()));
        let sub = dir.join("chats").join("parent-session");
        std::fs::create_dir_all(&sub).unwrap();
        let sub_file = sub.join("agent-1.jsonl");
        std::fs::write(&sub_file, "{\"sessionId\":\"a\"}\n").unwrap();
        let main_file = dir
            .join("chats")
            .join("session-2026-12-17T10-00-abcd1234.jsonl");
        std::fs::write(&main_file, "{\"sessionId\":\"b\"}\n").unwrap();
        assert!(is_subagent(&sub_file));
        assert!(!is_subagent(&main_file));
        // Marked in its first line, wherever it lives.
        let marked = dir.join("elsewhere.jsonl");
        std::fs::write(&marked, "{\"kind\":\"subagent\"}\n{\"kind\":\"main\"}\n").unwrap();
        assert!(is_subagent(&marked));
        assert!(!is_subagent(&dir.join("missing.jsonl")));

        db.kv_set(&format!("gemini_headless:{session}"), "0")
            .unwrap();
        let v = payload(
            "BeforeAgent",
            json!({"prompt": "hi", "transcript_path": sub_file.to_string_lossy()}),
        );
        let mut input = translate(&v);
        annotate(&db, &h, &v, &mut input, now).unwrap();
        assert!(input.headless);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn only_a_prompt_on_the_command_line_is_headless() {
        let headless = |line: &str| args_are_headless(&args(line));
        assert!(headless(
            r#"node /usr/lib/node_modules/@google/gemini-cli/dist/index.js -p "fix the build""#
        ));
        assert!(headless("node gemini.js --prompt 'fix it'"));
        assert!(headless("gemini --model gemini-3-flash --prompt=hello"));
        assert!(headless(
            r#""C:\Program Files\nodejs\node.exe" C:\Users\me\AppData\Roaming\npm\node_modules\@google\gemini-cli\bundle\gemini.js -y -p "hi""#
        ));
        // Interactive: no prompt flag, a positional prompt, `-i`, an editor driving it.
        assert!(!headless("node gemini.js"));
        assert!(!headless(r#"node gemini.js "what does -p do""#));
        assert!(!headless(r#"node gemini.js -i "start here""#));
        assert!(!headless("node gemini.js --experimental-acp"));
        assert!(!headless("node gemini.js -m gemini-3-flash"));
        // Flags after `--` belong to the prompt.
        assert!(!headless("node gemini.js -- -p"));
        // A flag before the program's own name isn't Gemini CLI's (`node -p` prints).
        assert!(!headless("node -p gemini.js"));
    }

    #[test]
    fn the_gemini_process_is_found_above_the_hooks_shell() {
        let chain =
            |lines: &[&str]| -> Vec<Vec<String>> { lines.iter().map(|l| args(l)).collect() };
        // Windows: the probe, then our daemon's shell, then Gemini CLI's relaunched child.
        let found = chain(&[
            r#"powershell.exe -NoProfile -Command "$p=$PID; Get-CimInstance Win32_Process""#,
            r#"powershell.exe -NoProfile -NonInteractive -Command "& 'C:\H\hindsight-daemon.exe' emit --source gemini-cli""#,
            r#"node.exe --max-old-space-size=8192 C:\x\gemini-cli\bundle\gemini.js -p "ship it""#,
            r"node.exe C:\x\gemini-cli\bundle\gemini.js",
            "pwsh.exe",
        ]);
        assert_eq!(headless_from_chain(&found), Some(true));
        let typed = chain(&[
            "bash -c \"/home/me/hindsight-daemon emit --source gemini-cli\"",
            "node /usr/bin/gemini",
            "zsh",
        ]);
        assert_eq!(headless_from_chain(&typed), Some(false));
        // The closest `gemini` wins over one further up (a script that calls gemini -p).
        let nested = chain(&["node /usr/bin/gemini", "bash gemini-wrapper.sh -p"]);
        assert_eq!(headless_from_chain(&nested), Some(false));
        // Nothing named gemini above us: unknown, which counts as attended.
        assert_eq!(headless_from_chain(&chain(&["zsh", "login"])), None);
        assert_eq!(headless_from_chain(&[]), None);
    }

    #[test]
    fn command_lines_split_like_a_shell() {
        assert_eq!(
            args(r#"a "b c" 'd e' f"g h"i"#),
            ["a", "b c", "d e", "fg hi"]
        );
        assert_eq!(args(r#"x "" y"#), ["x", "", "y"]);
        assert!(args("   ").is_empty());
    }

    #[test]
    fn a_tool_call_keeps_its_name_its_hashed_file_and_its_lines_but_not_its_text() {
        let edit = payload(
            "AfterTool",
            json!({
                "tool_name": "replace",
                "tool_input": {"file_path": "/home/me/proj/src/lib.rs", "instruction": "rename secret_thing",
                    "old_string": "fn a() {}", "new_string": "fn b() {}\nfn c() {}"},
                "tool_response": {"llmContent": "Successfully modified file with secret output", "returnDisplay": "diff"}
            }),
        );
        let events = events(&edit, false);
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(e.kind, EventKind::ToolUsed);
        assert_eq!(e.meta.tool_name.as_deref(), Some("replace"));
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        assert!(e.meta.entity_hash.is_some());
        assert_eq!(
            (e.meta.lines_added, e.meta.lines_removed),
            (Some(2), Some(1))
        );
        assert_eq!(e.meta.tool_failed, None);
        let stored = serde_json::to_string(&events).unwrap();
        for leak in [
            "secret_thing",
            "secret output",
            "fn b()",
            "/home/me/proj/src",
        ] {
            assert!(!stored.contains(leak), "{leak} leaked: {stored}");
        }

        let write = payload(
            "AfterTool",
            json!({"tool_name": "write_file",
                "tool_input": {"file_path": "/home/me/proj/app.py", "content": "a\nb\nc"},
                "tool_response": {}}),
        );
        let e = &events_of(&write)[0];
        assert_eq!(
            (e.meta.lines_added, e.meta.language.as_deref()),
            (Some(3), Some("Python"))
        );

        // A failed call says so, keeps no lines, and its error text is never looked at.
        let failed = payload(
            "AfterTool",
            json!({"tool_name": "replace",
                "tool_input": {"file_path": "/home/me/proj/a.rs", "old_string": "x", "new_string": "y\nz"},
                "tool_response": {"error": {"message": "could not find secret_text in /home/me/x", "type": "EDIT_NO_OCCURRENCE_FOUND"}}}),
        );
        let events = events_of(&failed);
        assert_eq!(events[0].meta.tool_failed, Some(true));
        assert_eq!(events[0].meta.lines_added, None);
        let stored = serde_json::to_string(&events).unwrap();
        assert!(
            !stored.contains("secret_text") && !stored.contains("NO_OCCURRENCE"),
            "{stored}"
        );

        // Searching and shell calls have a name and nothing about files.
        let shell = payload(
            "AfterTool",
            json!({"tool_name": "run_shell_command",
                "tool_input": {"command": "cat ~/.ssh/id_rsa", "dir_path": "/home/me/proj"},
                "tool_response": {"llmContent": "-----BEGIN PRIVATE KEY-----"}}),
        );
        let events = events_of(&shell);
        assert_eq!(
            events[0].meta.tool_name.as_deref(),
            Some("run_shell_command")
        );
        assert_eq!(events[0].meta.entity_hash, None);
        let stored = serde_json::to_string(&events).unwrap();
        assert!(
            !stored.contains("id_rsa") && !stored.contains("PRIVATE"),
            "{stored}"
        );

        // An internal docs page isn't one of your files.
        let docs = payload(
            "AfterTool",
            json!({"tool_name": "get_internal_docs", "tool_input": {"path": "cli/sandbox.md"}}),
        );
        assert_eq!(events_of(&docs)[0].meta.entity_hash, None);
        // `BeforeTool` only starts a clock.
        let before = payload(
            "BeforeTool",
            json!({"tool_name": "replace", "tool_input": {}}),
        );
        assert!(events_of(&before).is_empty());
    }

    fn events_of(v: &Value) -> Vec<hindsight_core::Event> {
        events(v, false)
    }

    #[test]
    fn a_tool_calls_duration_is_the_time_between_its_two_hooks() {
        let db = Db::open_in_memory().unwrap();
        let h = db.hasher().unwrap();
        let now = Utc::now();
        let call =
            json!({"tool_name": "run_shell_command", "tool_input": {"command": "cargo test"}});
        let at = |event: &str, ts: &str| {
            let mut v = payload(event, call.clone());
            v["timestamp"] = json!(ts);
            v
        };
        let before = at("BeforeTool", "2026-12-17T10:00:00.000Z");
        let mut input = translate(&before);
        annotate(&db, &h, &before, &mut input, now).unwrap();

        let after = at("AfterTool", "2026-12-17T10:00:02.500Z");
        let mut input = translate(&after);
        annotate(&db, &h, &after, &mut input, now).unwrap();
        assert_eq!(input.duration_ms, Some(2500));
        let e = &crate::hook::map_hook(&input, Source::gemini_cli(), now, &h)[0];
        assert_eq!(e.meta.duration_ms, Some(2500));

        // The start is used up; a call we never saw start has no duration.
        let mut again = translate(&after);
        annotate(&db, &h, &after, &mut again, now).unwrap();
        assert_eq!(again.duration_ms, None);

        // A call that never finished is cleaned up when the run ends.
        annotate(&db, &h, &before, &mut translate(&before), now).unwrap();
        let end = payload("AfterAgent", json!({"prompt_response": "done"}));
        annotate(
            &db,
            &h,
            &end,
            &mut translate(&end),
            now + Duration::seconds(1),
        )
        .unwrap();
        let session = h.hash("7f1c-secret-session");
        assert!(db
            .kv_take_prefix(&session_prefix(&session))
            .unwrap()
            .is_empty());
    }

    fn chat(lines: &[Value]) -> String {
        lines.iter().map(|l| format!("{l}\n")).collect()
    }

    fn reply(id: &str, text: &str, tokens: Value) -> Value {
        json!({"id": id, "timestamp": "2026-12-17T10:00:05.000Z", "type": "gemini",
            "content": text, "model": "gemini-3.5-flash", "tokens": tokens})
    }

    fn tokens(input: u64, output: u64, cached: u64, thoughts: u64, tool: u64) -> Value {
        json!({"input": input, "output": output, "cached": cached, "thoughts": thoughts,
            "tool": tool, "total": input + output + thoughts + tool})
    }

    #[test]
    fn a_runs_tokens_are_what_the_model_used_since_the_last_prompt() {
        let text = chat(&[
            json!({"sessionId": "s", "projectHash": "p", "startTime": "2026-12-17T10:00:00Z"}),
            json!({"id": "u1", "type": "user", "content": "an earlier prompt"}),
            reply("g1", "an earlier answer", tokens(1000, 100, 0, 0, 0)),
            json!({"id": "u2", "type": "user", "content": "secret prompt text"}),
            // The first request ended in tool calls; its message is written again with the
            // tool results, so it counts once.
            reply("g2", "Let me look.", tokens(500, 20, 400, 30, 0)),
            reply("g2", "Let me look.", tokens(500, 20, 400, 30, 0)),
            json!({"id": "i1", "type": "info", "content": "noise"}),
            json!({"$patch": {"id": "g2", "content": "changed"}}),
            reply("g3", "All done, it builds.", tokens(900, 60, 800, 10, 5)),
        ]);
        let run = parse_run(text.as_bytes());
        assert_eq!(
            run.tokens,
            Tokens {
                // (500 - 400) + (900 - 800) + 5 tool-use prompt tokens
                input: 205,
                // 20 + 30 thoughts, 60 + 10
                output: 120,
                cache_read: 1200,
                cache_write: 0
            }
        );
        assert_eq!(run.model.as_deref(), Some("gemini-3.5-flash"));
        assert_eq!(
            run.reply_chars,
            ("Let me look.".len() + "All done, it builds.".len()) as u64
        );
    }

    #[test]
    fn a_tool_result_is_not_a_prompt_so_a_run_with_tool_calls_counts_every_request() {
        // The shape of a real chat file (Gemini CLI 0.74.1): the context note, your prompt,
        // the model's request for a tool (its record is written three times, once more with
        // the tool call), the tool's result as a `user` message, then the answer.
        let text = chat(&[
            json!({"sessionId": "s", "projectHash": "p", "startTime": "2026-12-17T22:15:00Z", "kind": "main"}),
            json!({"id": "c1", "type": "user", "content": [{"text": "<session_context>\nThis is the Gemini CLI."}]}),
            json!({"$set": {"lastUpdated": "2026-12-17T22:15:01Z"}}),
            json!({"id": "u1", "type": "user", "content": [{"text": "please create out.txt"}]}),
            json!({"$set": {"lastUpdated": "2026-12-17T22:15:01Z"}}),
            reply("g1", "", tokens(1000, 20, 400, 30, 0)),
            reply("g1", "", tokens(1000, 20, 400, 30, 0)),
            json!({"id": "r1", "type": "user", "content": [
                {"functionResponse": {"id": "write_file_1", "name": "write_file", "response": {"output": "ok"}}}]}),
            reply("g2", "All done, file written.", tokens(1200, 12, 800, 0, 0)),
        ]);
        let run = parse_run(text.as_bytes());
        assert_eq!(
            run.tokens,
            Tokens {
                input: (1000 - 400) + (1200 - 800),
                output: 20 + 30 + 12,
                cache_read: 400 + 800,
                cache_write: 0
            }
        );
        assert_eq!(run.reply_chars, "All done, file written.".len() as u64);
        // Only the real prompt counts as one: a second run starts after it.
        let more = format!(
            "{text}{}",
            chat(&[
                json!({"id": "u2", "type": "user", "content": "now delete it"}),
                reply("g3", "Deleted.", tokens(50, 5, 0, 0, 0)),
            ])
        );
        assert_eq!(parse_run(more.as_bytes()).tokens.output, 5);
    }

    #[test]
    fn rewinds_and_older_chat_files_are_read_too() {
        let rewound = chat(&[
            json!({"id": "u1", "type": "user", "content": "a"}),
            reply("g1", "x", tokens(10, 1, 0, 0, 0)),
            json!({"id": "u2", "type": "user", "content": "b"}),
            reply("g2", "y", tokens(20, 2, 0, 0, 0)),
            json!({"$rewindTo": "u2"}),
            json!({"id": "u3", "type": "user", "content": "c"}),
            reply("g4", "z", tokens(30, 3, 0, 0, 0)),
        ]);
        let run = parse_run(rewound.as_bytes());
        assert_eq!((run.tokens.input, run.tokens.output), (30, 3));

        // Before JSONL: one document, pretty printed.
        let old = serde_json::to_string_pretty(&json!({
            "sessionId": "s", "projectHash": "p",
            "messages": [
                {"id": "u1", "type": "user", "content": "a"},
                {"id": "g1", "type": "gemini", "content": "hello", "model": "gemini-2.5-pro",
                 "tokens": {"input": 7, "output": 2, "cached": 0, "thoughts": 1, "tool": 0, "total": 10}}
            ]
        }))
        .unwrap();
        let run = parse_run(old.as_bytes());
        assert_eq!(
            (run.tokens.input, run.tokens.output, run.reply_chars),
            (7, 3, 5)
        );
        assert_eq!(run.model.as_deref(), Some("gemini-2.5-pro"));

        // Odd input counts as nothing rather than failing.
        assert_eq!(parse_run(b"not json\n{\"id\": 5}\n"), RunUsage::default());
        assert_eq!(parse_run(b""), RunUsage::default());
    }

    #[test]
    fn the_finished_run_carries_tokens_and_how_much_was_said() {
        let db = Db::open_in_memory().unwrap();
        let h = db.hasher().unwrap();
        let path =
            std::env::temp_dir().join(format!("hindsight-gchat-{}.jsonl", uuid::Uuid::now_v7()));
        std::fs::write(
            &path,
            chat(&[
                json!({"id": "u1", "type": "user", "content": "do it"}),
                reply("g1", "Done with the change.", tokens(100, 10, 0, 0, 0)),
            ]),
        )
        .unwrap();
        let v = payload(
            "AfterAgent",
            json!({"prompt": "do it", "prompt_response": "Done with the change.",
                "stop_hook_active": false, "transcript_path": path.to_string_lossy()}),
        );
        let mut input = translate(&v);
        annotate(&db, &h, &v, &mut input, Utc::now()).unwrap();
        let usage = input.agent_usage.as_ref().unwrap();
        assert_eq!((usage.input, usage.output), (100, 10));
        assert_eq!(usage.model.as_deref(), Some("gemini-3.5-flash"));
        assert_eq!(usage.reply_chars, Some(21));
        let events = crate::hook::map_hook(&input, Source::gemini_cli(), Utc::now(), &h);
        assert_eq!(events[0].kind, EventKind::AgentRunFinished);

        // No chat file to read: the reply's length still comes from the payload.
        let v = payload(
            "AfterAgent",
            json!({"prompt_response": "Hi!", "transcript_path": ""}),
        );
        let mut input = translate(&v);
        annotate(&db, &h, &v, &mut input, Utc::now()).unwrap();
        let usage = input.agent_usage.as_ref().unwrap();
        assert_eq!(
            (usage.input, usage.output, usage.reply_chars),
            (0, 0, Some(3))
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn the_chat_files_tail_is_read_from_a_whole_line() {
        let path =
            std::env::temp_dir().join(format!("hindsight-gtail-{}.jsonl", uuid::Uuid::now_v7()));
        std::fs::write(
            &path,
            chat(&[
                json!({"id": "u1", "type": "user", "content": "q"}),
                reply("g1", "a", tokens(4, 1, 0, 0, 0)),
            ]),
        )
        .unwrap();
        let run = run_usage(&path).unwrap();
        assert_eq!((run.tokens.input, run.tokens.output), (4, 1));
        assert!(run_usage(&path.with_extension("missing")).is_err());
        let _ = std::fs::remove_file(&path);
    }
}
