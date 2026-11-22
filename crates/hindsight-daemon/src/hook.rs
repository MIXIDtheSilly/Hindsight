//! Maps Claude Code hook payloads (JSON on stdin) to Hindsight events.
//!
//! Field names follow the Claude Code hooks documentation
//! (<https://code.claude.com/docs/en/hooks>): every hook receives `session_id`, `cwd` and
//! `hook_event_name`; `UserPromptSubmit` adds `prompt`; `PostToolUse` adds `tool_name`,
//! `tool_input`, `tool_response`, `tool_use_id` and optionally `duration_ms`; `Stop` adds
//! `stop_hook_active` and `last_assistant_message`; `SessionStart` adds `source`, `model`.
//!
//! The OpenCode plugin (`adapters/opencode`) sends the same payloads, with OpenCode's tool
//! names and field spellings (`edit` and `oldString`, `patch` and `patchText`), adds
//! `AgentRunStart` for runs nobody prompted, and puts the run's token counts in `agent_usage`
//! on `Stop`, since OpenCode keeps no transcript file.
//!
//! **Privacy:** the prompt, file paths, file contents and tool output are read only to
//! compute a length, a line count or a keyed hash. None of them is stored. On `Stop` the
//! session transcript (or the usage the agent reports) is read for its token counts and
//! model id only.
//!
//! Keyed hashes of the lines the agent adds are kept in a local-only table (never
//! uploaded), so the daemon can later tell how much of the agent's code you kept.

use std::collections::{HashMap, HashSet};
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

use chrono::{DateTime, Utc};
use hindsight_core::pricing::Tokens;
use hindsight_core::privacy::Hasher;
use hindsight_core::{Event, EventKind, EventMeta, Source};
use serde::Deserialize;
use serde_json::Value;

/// The subset of the hook payload we read. Unknown fields are ignored.
#[derive(Debug, Default, Deserialize)]
pub struct HookInput {
    pub hook_event_name: Option<String>,
    pub session_id: Option<String>,
    pub cwd: Option<String>,
    // UserPromptSubmit
    pub prompt: Option<String>,
    // PostToolUse
    pub tool_name: Option<String>,
    pub tool_input: Option<Value>,
    pub duration_ms: Option<u64>,
    // Every hook: where Claude Code keeps the session transcript (read on Stop for tokens).
    pub transcript_path: Option<String>,
    // Stop, from agents with no transcript to read (the OpenCode plugin): the run's usage.
    pub agent_usage: Option<ReportedUsage>,
}

/// Token use an agent counted itself over a run. Numbers and the model id only.
#[derive(Debug, Default, Deserialize)]
pub struct ReportedUsage {
    pub model: Option<String>,
    #[serde(default)]
    pub input: u64,
    #[serde(default)]
    pub output: u64,
    #[serde(default)]
    pub cache_read: u64,
    #[serde(default)]
    pub cache_write: u64,
}

impl ReportedUsage {
    pub fn tokens(&self) -> Tokens {
        Tokens {
            input: self.input,
            output: self.output,
            cache_read: self.cache_read,
            cache_write: self.cache_write,
        }
    }
}

/// Decode raw stdin bytes. Hooks normally send UTF-8, but Windows PowerShell 5.1 can pipe
/// text with a UTF-8 BOM or as UTF-16LE, so tolerate both instead of dropping the event.
pub fn decode_stdin(bytes: &[u8]) -> String {
    if let Some(rest) = bytes.strip_prefix(&[0xFF, 0xFE]) {
        let units: Vec<u16> = rest
            .chunks_exact(2)
            .map(|c| u16::from_le_bytes([c[0], c[1]]))
            .collect();
        return String::from_utf16_lossy(&units);
    }
    let bytes = bytes.strip_prefix(&[0xEF, 0xBB, 0xBF]).unwrap_or(bytes);
    String::from_utf8_lossy(bytes).trim().to_string()
}

/// Project name for a working directory: the git root's directory name, falling back to
/// the working directory's own name.
pub fn project_from_cwd(cwd: &str) -> Option<String> {
    let path = Path::new(cwd);
    let root = path
        .ancestors()
        .take(40)
        .find(|p| p.join(".git").exists())
        .unwrap_or(path);
    root.file_name().map(|n| n.to_string_lossy().into_owned())
}

pub fn language_from_path(path: &str) -> Option<&'static str> {
    let ext = Path::new(path).extension()?.to_str()?.to_ascii_lowercase();
    Some(match ext.as_str() {
        "rs" => "Rust",
        "py" => "Python",
        "js" | "mjs" | "cjs" => "JavaScript",
        "ts" | "mts" | "cts" => "TypeScript",
        "tsx" => "TSX",
        "jsx" => "JSX",
        "svelte" => "Svelte",
        "vue" => "Vue",
        "go" => "Go",
        "java" => "Java",
        "kt" => "Kotlin",
        "swift" => "Swift",
        "c" | "h" => "C",
        "cpp" | "cc" | "hpp" => "C++",
        "cs" => "C#",
        "rb" => "Ruby",
        "php" => "PHP",
        "html" => "HTML",
        "css" | "scss" => "CSS",
        "json" => "JSON",
        "toml" => "TOML",
        "yml" | "yaml" => "YAML",
        "md" => "Markdown",
        "sql" => "SQL",
        "sh" | "bash" => "Shell",
        _ => return None,
    })
}

fn str_field<'a>(v: &'a Value, key: &str) -> Option<&'a str> {
    v.get(key).and_then(Value::as_str)
}

/// First of `keys` that holds a string: Claude Code spells its fields `old_string`, OpenCode
/// `oldString`.
fn str_any<'a>(v: &'a Value, keys: &[&str]) -> Option<&'a str> {
    keys.iter().find_map(|k| str_field(v, k))
}

const NEW_TEXT_KEYS: [&str; 2] = ["new_string", "newString"];
const OLD_TEXT_KEYS: [&str; 2] = ["old_string", "oldString"];

/// Lines an editing tool call wrote and replaced. `None` where the call doesn't say.
struct EditedLines<'a> {
    added: Option<Vec<&'a str>>,
    removed: Option<Vec<&'a str>>,
}

/// The added and removed lines of an editing tool call: Claude Code's `Write`, `Edit` and
/// `MultiEdit`, and OpenCode's `write`, `edit` and `patch`. `None` for any other tool.
fn edited_lines<'a>(tool: &str, input: &'a Value) -> Option<EditedLines<'a>> {
    let lines = |s: &'a str| s.lines().collect::<Vec<_>>();
    match tool.to_ascii_lowercase().as_str() {
        "write" => Some(EditedLines {
            added: str_field(input, "content").map(lines),
            removed: None,
        }),
        "edit" => Some(EditedLines {
            added: str_any(input, &NEW_TEXT_KEYS).map(lines),
            removed: str_any(input, &OLD_TEXT_KEYS).map(lines),
        }),
        "multiedit" => {
            let edits = input.get("edits").and_then(Value::as_array)?;
            let (mut added, mut removed) = (Vec::new(), Vec::new());
            for e in edits {
                added.extend(str_any(e, &NEW_TEXT_KEYS).map(lines).unwrap_or_default());
                removed.extend(str_any(e, &OLD_TEXT_KEYS).map(lines).unwrap_or_default());
            }
            Some(EditedLines {
                added: Some(added),
                removed: Some(removed),
            })
        }
        "patch" => str_field(input, "patchText").map(patch_lines),
        _ => None,
    }
}

/// The lines a `*** Begin Patch` style patch adds (`+`) and removes (`-`). Section headers
/// (`*** Update File: ...`), hunk markers (`@@`) and context lines are neither.
fn patch_lines(patch: &str) -> EditedLines<'_> {
    let (mut added, mut removed) = (Vec::new(), Vec::new());
    for line in patch.lines().filter(|l| !l.starts_with("***")) {
        if let Some(l) = line.strip_prefix('+') {
            added.push(l);
        } else if let Some(l) = line.strip_prefix('-') {
            removed.push(l);
        }
    }
    EditedLines {
        added: Some(added),
        removed: Some(removed),
    }
}

/// The first file a patch adds or updates, to name its language.
fn patch_first_path(patch: &str) -> Option<&str> {
    patch.lines().find_map(|l| {
        let rest = l
            .strip_prefix("*** Add File")
            .or_else(|| l.strip_prefix("*** Update File"))?;
        let path = rest.trim_start_matches(':').trim();
        (!path.is_empty()).then_some(path)
    })
}

/// (added, removed) line counts for an editing tool call, without keeping any text.
fn edit_lines(tool: &str, input: &Value) -> (Option<u32>, Option<u32>) {
    let Some(edit) = edited_lines(tool, input) else {
        return (None, None);
    };
    let count = |l: Option<Vec<&str>>| l.map(|l| u32::try_from(l.len()).unwrap_or(u32::MAX));
    (count(edit.added), count(edit.removed))
}

/// Shortest trimmed line worth tracking: `}`, `fi` or a blank line says nothing about
/// whether the agent's code survived.
const MIN_TRACKED_LINE: usize = 12;

/// The normalized form of a line that kept-code tracking compares, if it is worth tracking.
pub fn tracked_line(line: &str) -> Option<&str> {
    let t = line.trim();
    (t.chars().count() >= MIN_TRACKED_LINE).then_some(t)
}

/// Keyed hash of a tracked line. Same hasher, same line, same hash, on this computer only.
pub fn line_hash(hasher: &Hasher, line: &str) -> String {
    hasher.hash(&format!("line\0{line}"))
}

/// Keyed hashes of the lines an editing tool call added, minus lines it only moved (they
/// were in the text it replaced).
pub fn ai_line_hashes(input: &HookInput, hasher: &Hasher) -> Vec<String> {
    if input.hook_event_name.as_deref() != Some("PostToolUse") {
        return Vec::new();
    }
    let (Some(tool), Some(ti)) = (input.tool_name.as_deref(), input.tool_input.as_ref()) else {
        return Vec::new();
    };
    let Some(edit) = edited_lines(tool, ti) else {
        return Vec::new();
    };
    let old: HashSet<&str> = edit
        .removed
        .iter()
        .flatten()
        .copied()
        .filter_map(tracked_line)
        .collect();
    let mut seen = HashSet::new();
    edit.added
        .iter()
        .flatten()
        .copied()
        .filter_map(tracked_line)
        .filter(|l| !old.contains(l) && seen.insert(*l))
        .map(|l| line_hash(hasher, l))
        .collect()
}

/// Most transcript bytes read in one go; a longer backlog is skipped, not parsed.
const MAX_TRANSCRIPT_READ: u64 = 64 * 1024 * 1024;

/// Token use recorded in a Claude Code transcript after byte `offset`.
#[derive(Debug, Default, PartialEq)]
pub struct TranscriptUsage {
    pub tokens: Tokens,
    /// The model of the last assistant message read.
    pub model: Option<String>,
    /// Where the next read should start: just after the last complete line.
    pub next_offset: u64,
}

/// Sum `message.usage` of assistant entries in the complete lines after `offset`. Claude
/// Code writes one entry per content block, each repeating the message's usage, so entries
/// are counted once per message id. Only numbers and the model id are kept.
///
/// With `since`, entries timestamped before it are skipped: on the first read of a session
/// (no offset yet) the transcript can hold usage from before Hindsight tracked the session,
/// or history carried over from a resumed one, which belongs to no run recorded here.
pub fn transcript_usage(
    path: &Path,
    offset: u64,
    since: Option<DateTime<Utc>>,
) -> std::io::Result<TranscriptUsage> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len < offset {
        // Rewritten (compacted) since last time: start over from the end, never re-count.
        return Ok(TranscriptUsage {
            next_offset: len,
            ..TranscriptUsage::default()
        });
    }
    let start = offset.max(len.saturating_sub(MAX_TRANSCRIPT_READ));
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(len - start).read_to_end(&mut buf)?;
    let complete = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    let mut per_message: HashMap<String, (Tokens, Option<String>)> = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    for (n, line) in buf[..complete].split(|&b| b == b'\n').enumerate() {
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        if let Some(since) = since {
            let at = v
                .get("timestamp")
                .and_then(Value::as_str)
                .and_then(|s| DateTime::parse_from_rfc3339(s).ok());
            if at.is_some_and(|at| at < since) {
                continue;
            }
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        let Some(usage) = msg.get("usage") else {
            continue;
        };
        let model = msg
            .get("model")
            .and_then(Value::as_str)
            .filter(|m| !m.starts_with('<'))
            .map(str::to_string);
        let id = msg
            .get("id")
            .and_then(Value::as_str)
            .map_or_else(|| format!("line{n}"), str::to_string);
        let num = |k: &str| usage.get(k).and_then(Value::as_u64).unwrap_or(0);
        let tokens = Tokens {
            input: num("input_tokens"),
            output: num("output_tokens"),
            cache_read: num("cache_read_input_tokens"),
            cache_write: num("cache_creation_input_tokens"),
        };
        if !per_message.contains_key(&id) {
            order.push(id.clone());
        }
        // Later entries of a message carry the final output count.
        per_message.insert(id, (tokens, model));
    }
    let mut out = TranscriptUsage {
        next_offset: start + complete as u64,
        ..TranscriptUsage::default()
    };
    for id in order {
        if let Some((t, model)) = per_message.remove(&id) {
            out.tokens.add(&t);
            if model.is_some() {
                out.model = model;
            }
        }
    }
    Ok(out)
}

/// Prompts Claude Code submits by itself rather than the user typing them. Only the opening
/// tag is looked at; a prompt with IDE context (`<ide_selection>` ...) is still the user's.
fn is_automated_prompt(prompt: &str) -> bool {
    const TAGS: [&str; 3] = [
        "<task-notification>",
        "<agent-message",
        "<cross-session-message",
    ];
    let p = prompt.trim_start();
    TAGS.iter().any(|t| p.starts_with(t))
}

/// Convert one hook payload into zero or more events.
pub fn map_hook(
    input: &HookInput,
    source: Source,
    now: DateTime<Utc>,
    hasher: &Hasher,
) -> Vec<Event> {
    let project = input.cwd.as_deref().and_then(project_from_cwd);
    let session_hash = input.session_id.as_deref().map(|s| hasher.hash(s));
    let new_event = |kind: EventKind, mut meta: EventMeta| {
        meta.session_hash.clone_from(&session_hash);
        Event::new(now, source.clone(), kind)
            .with_project(project.clone())
            .with_meta(meta)
    };

    match input.hook_event_name.as_deref() {
        Some("UserPromptSubmit") => {
            let prompt = input.prompt.as_deref().unwrap_or("");
            // Claude Code feeds some messages to the agent as prompts on its own (a background
            // task finished, a subagent or another session wrote in). The agent runs, but
            // nobody prompted it, so it's no human signal.
            if is_automated_prompt(prompt) {
                return vec![new_event(EventKind::AgentRunStarted, EventMeta::default())];
            }
            // Claude Code cannot tell us typed-vs-pasted, so that ratio stays unset.
            let prompt_meta = hasher.prompt_meta(prompt, None);
            vec![
                new_event(EventKind::PromptSubmitted, prompt_meta),
                new_event(EventKind::AgentRunStarted, EventMeta::default()),
            ]
        }
        Some("PostToolUse") => {
            let tool = input.tool_name.clone().unwrap_or_default();
            let mut meta = EventMeta {
                tool_name: Some(tool.clone()),
                duration_ms: input.duration_ms,
                ..EventMeta::default()
            };
            if let Some(ti) = &input.tool_input {
                let path = str_any(ti, &["file_path", "notebook_path", "path", "filePath"])
                    .or_else(|| str_field(ti, "patchText").and_then(patch_first_path));
                if let Some(p) = path {
                    meta.entity_hash = Some(hasher.hash(p));
                    meta.language = language_from_path(p).map(str::to_string);
                }
                (meta.lines_added, meta.lines_removed) = edit_lines(&tool, ti);
            }
            vec![new_event(EventKind::ToolUsed, meta)]
        }
        Some("Stop") => vec![new_event(EventKind::AgentRunFinished, EventMeta::default())],
        // From the OpenCode plugin: a run began that nobody prompted (a background task
        // finished, a queued message). The agent works, but it is no human signal.
        Some("AgentRunStart") => vec![new_event(EventKind::AgentRunStarted, EventMeta::default())],
        // SessionStart only tells us a session began; it carries no attention signal.
        _ => Vec::new(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    fn hasher() -> Hasher {
        Hasher::new([9; 32])
    }

    fn parse(v: Value) -> HookInput {
        serde_json::from_value(v).unwrap()
    }

    fn map(v: Value) -> Vec<Event> {
        map_hook(&parse(v), Source::ClaudeCode, Utc::now(), &hasher())
    }

    #[test]
    fn ai_lines_skip_short_and_moved_lines() {
        let input = parse(json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "/p/a.rs",
                "old_string": "fn keep_me_around() {}\n}",
                "new_string": "fn keep_me_around() {}\nlet brand_new_line = 42;\n}\nlet brand_new_line = 42;"
            }
        }));
        let hashes = ai_line_hashes(&input, &hasher());
        // Only the one new, long-enough line, once.
        assert_eq!(
            hashes,
            vec![line_hash(&hasher(), "let brand_new_line = 42;")]
        );
        let read = parse(
            json!({"hook_event_name": "PostToolUse", "tool_name": "Read",
            "tool_input": {"file_path": "/p/a.rs"}}),
        );
        assert!(ai_line_hashes(&read, &hasher()).is_empty());
    }

    #[test]
    fn transcript_usage_counts_each_message_once_and_resumes() {
        let path =
            std::env::temp_dir().join(format!("hindsight-tx-{}.jsonl", uuid::Uuid::now_v7()));
        let entry = |id: &str, out: u64| {
            json!({"type": "assistant", "message": {"id": id, "model": "claude-opus-5-5",
                "content": [{"type": "text", "text": "secret words"}],
                "usage": {"input_tokens": 10, "output_tokens": out,
                          "cache_read_input_tokens": 100, "cache_creation_input_tokens": 5}}})
            .to_string()
        };
        let user = json!({"type": "user", "message": {"content": "prompt"}}).to_string();
        // m1 is split into two entries; the last line is still being written.
        let text = format!(
            "{user}\n{}\n{}\n{}\n{{\"type\":\"assi",
            entry("m1", 3),
            entry("m1", 7),
            entry("m2", 1)
        );
        std::fs::write(&path, &text).unwrap();
        let u = transcript_usage(&path, 0, None).unwrap();
        assert_eq!(
            u.tokens,
            Tokens {
                input: 20,
                output: 8,
                cache_read: 200,
                cache_write: 10
            }
        );
        assert_eq!(u.model.as_deref(), Some("claude-opus-5-5"));
        assert!(u.next_offset < text.len() as u64);

        // Nothing new after the offset: nothing counted twice.
        let again = transcript_usage(&path, u.next_offset, None).unwrap();
        assert_eq!(again.tokens, Tokens::default());
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn transcript_usage_skips_entries_from_before_tracking() {
        let path =
            std::env::temp_dir().join(format!("hindsight-tx-{}.jsonl", uuid::Uuid::now_v7()));
        let entry = |id: &str, at: &str, out: u64| {
            json!({"type": "assistant", "timestamp": at, "message": {"id": id,
                "model": "claude-opus-5-5",
                "usage": {"input_tokens": 1, "output_tokens": out}}})
            .to_string()
        };
        let text = format!(
            "{}\n{}\n{}\n",
            entry("old", "2026-11-21T12:00:00.000Z", 1000),
            entry("new", "2026-11-21T17:43:50.500Z", 7),
            // No timestamp: kept, as before.
            json!({"type": "assistant", "message": {"id": "bare",
                "usage": {"output_tokens": 2}}})
        );
        std::fs::write(&path, &text).unwrap();
        let since = "2026-11-21T17:43:48Z".parse().unwrap();
        let u = transcript_usage(&path, 0, Some(since)).unwrap();
        assert_eq!(u.tokens.output, 9);
        // Everything read is consumed, skipped or not: the next run starts after it.
        assert_eq!(u.next_offset, text.len() as u64);
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn prompt_submit_stores_length_and_hash_only() {
        let secret = "please refactor secret_function() in /home/me/private.rs";
        let events = map(json!({
            "session_id": "abc123",
            "transcript_path": "/x/y.jsonl",
            "cwd": "/home/me/proj",
            "permission_mode": "default",
            "hook_event_name": "UserPromptSubmit",
            "prompt": secret
        }));
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].kind, EventKind::PromptSubmitted);
        assert_eq!(events[1].kind, EventKind::AgentRunStarted);
        assert_eq!(events[0].meta.text_len, Some(secret.chars().count() as u32));
        assert!(events[0].meta.content_hash.is_some());
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains("secret_function"));
        assert!(!json.contains("private.rs"));
        assert!(!json.contains("abc123"), "session id must be hashed");
    }

    #[test]
    fn automated_prompts_start_a_run_but_are_not_human_signals() {
        for prompt in [
            "<task-notification>\n<task-id>b1</task-id>\n<status>completed</status>",
            "  <agent-message from=\"fork\">done</agent-message>",
            "<cross-session-message from=\"other\">hi</cross-session-message>",
        ] {
            let events = map(json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}));
            let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
            assert_eq!(kinds, vec![EventKind::AgentRunStarted], "{prompt}");
        }
        // The user's own prompt with IDE context attached still counts.
        let events = map(json!({"hook_event_name": "UserPromptSubmit",
            "prompt": "<ide_selection>x</ide_selection> fix this"}));
        assert_eq!(events[0].kind, EventKind::PromptSubmitted);
    }

    #[test]
    fn post_tool_use_edit_counts_lines_and_hashes_path() {
        let events = map(json!({
            "session_id": "s",
            "cwd": "/home/me/proj",
            "hook_event_name": "PostToolUse",
            "tool_name": "Edit",
            "tool_input": {
                "file_path": "/home/me/proj/src/main.rs",
                "old_string": "a\nb",
                "new_string": "a\nb\nc\nd"
            },
            "tool_response": {"filePath": "/home/me/proj/src/main.rs"},
            "tool_use_id": "toolu_1",
            "duration_ms": 12
        }));
        assert_eq!(events.len(), 1);
        let m = &events[0].meta;
        assert_eq!(events[0].kind, EventKind::ToolUsed);
        assert_eq!(m.tool_name.as_deref(), Some("Edit"));
        assert_eq!(m.lines_added, Some(4));
        assert_eq!(m.lines_removed, Some(2));
        assert_eq!(m.language.as_deref(), Some("Rust"));
        assert_eq!(m.duration_ms, Some(12));
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains("main.rs"));
        assert!(!json.contains("src/"));
    }

    #[test]
    fn write_and_multiedit_line_counts() {
        let w = map(json!({
            "hook_event_name": "PostToolUse", "tool_name": "Write",
            "tool_input": {"file_path": "/a.py", "content": "x\ny\nz\n"}
        }));
        assert_eq!(w[0].meta.lines_added, Some(3));
        let m = map(json!({
            "hook_event_name": "PostToolUse", "tool_name": "MultiEdit",
            "tool_input": {"file_path": "/a.py", "edits": [
                {"old_string": "a", "new_string": "b\nc"},
                {"old_string": "d\ne", "new_string": "f"}
            ]}
        }));
        assert_eq!(
            (m[0].meta.lines_added, m[0].meta.lines_removed),
            (Some(3), Some(3))
        );
    }

    #[test]
    fn bash_tool_keeps_no_command_text() {
        let events = map(json!({
            "hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": "curl -H 'Authorization: sk-secret' https://x"},
            "tool_response": {"stdout": "top secret output"}
        }));
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains("sk-secret"));
        assert!(!json.contains("top secret"));
        assert_eq!(events[0].meta.tool_name.as_deref(), Some("Bash"));
    }

    #[test]
    fn stop_ends_the_run() {
        let events = map(json!({
            "hook_event_name": "Stop", "session_id": "s", "stop_hook_active": false,
            "last_assistant_message": "I changed secret stuff"
        }));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::AgentRunFinished);
        assert!(!serde_json::to_string(&events)
            .unwrap()
            .contains("secret stuff"));
    }

    fn map_opencode(v: Value) -> Vec<Event> {
        map_hook(&parse(v), Source::opencode(), Utc::now(), &hasher())
    }

    #[test]
    fn opencode_edit_counts_lines_and_keeps_no_text() {
        let events = map_opencode(json!({
            "session_id": "ses_secret123",
            "cwd": "/home/me/proj",
            "hook_event_name": "PostToolUse",
            "tool_name": "edit",
            "tool_input": {
                "path": "/home/me/proj/src/private_module.rs",
                "oldString": "a\nb",
                "newString": "a\nb\nlet api_key = \"hunter2\";\nd"
            }
        }));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].source, Source::opencode());
        let m = &events[0].meta;
        assert_eq!(m.tool_name.as_deref(), Some("edit"));
        assert_eq!((m.lines_added, m.lines_removed), (Some(4), Some(2)));
        assert_eq!(m.language.as_deref(), Some("Rust"));
        assert!(m.entity_hash.is_some());
        let json = serde_json::to_string(&events).unwrap();
        for secret in ["hunter2", "private_module", "src/", "ses_secret123"] {
            assert!(!json.contains(secret), "{secret}");
        }
    }

    #[test]
    fn opencode_write_and_old_claude_field_names_both_work() {
        let w = map_opencode(json!({
            "hook_event_name": "PostToolUse", "tool_name": "write",
            "tool_input": {"path": "/a.py", "content": "x\ny\nz\n"}
        }));
        assert_eq!(w[0].meta.lines_added, Some(3));
        assert_eq!(w[0].meta.lines_removed, None);
        // OpenCode 1 called the path `filePath`.
        let v1 = map_opencode(json!({
            "hook_event_name": "PostToolUse", "tool_name": "edit",
            "tool_input": {"filePath": "/a.ts", "oldString": "a", "newString": "b"}
        }));
        assert_eq!(v1[0].meta.language.as_deref(), Some("TypeScript"));
    }

    #[test]
    fn opencode_edits_leave_hashes_of_the_lines_the_agent_wrote() {
        let input = parse(json!({
            "hook_event_name": "PostToolUse",
            "tool_name": "edit",
            "tool_input": {
                "path": "/p/a.rs",
                "oldString": "fn keep_me_around() {}\n}",
                "newString": "fn keep_me_around() {}\nlet brand_new_line = 42;\n}"
            }
        }));
        assert_eq!(
            ai_line_hashes(&input, &hasher()),
            vec![line_hash(&hasher(), "let brand_new_line = 42;")]
        );
    }

    #[test]
    fn opencode_patch_counts_added_and_removed_lines() {
        let patch = "*** Begin Patch\n\
            *** Update File: /p/src/lib.rs\n\
            @@ fn main\n\
            \x20context line stays put\n\
            -let removed_long_line = 1;\n\
            +let added_long_line = 2;\n\
            +let kept_long_line = 3;\n\
            *** Add File: /p/notes.md\n\
            +# A new note\n\
            *** End Patch";
        let call = json!({
            "hook_event_name": "PostToolUse", "tool_name": "patch",
            "tool_input": {"patchText": patch}
        });
        let events = map_opencode(call.clone());
        let m = &events[0].meta;
        assert_eq!((m.lines_added, m.lines_removed), (Some(3), Some(1)));
        // Named by the first file it touches.
        assert_eq!(m.language.as_deref(), Some("Rust"));
        assert!(m.entity_hash.is_some());
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains("added_long_line"));
        assert!(!json.contains("lib.rs"));

        // Headers and hunk markers are no code; the added lines long enough are tracked.
        let hashes = ai_line_hashes(&parse(call), &hasher());
        assert_eq!(
            hashes,
            vec![
                line_hash(&hasher(), "let added_long_line = 2;"),
                line_hash(&hasher(), "let kept_long_line = 3;"),
                line_hash(&hasher(), "# A new note"),
            ]
        );
    }

    #[test]
    fn opencode_shell_and_read_calls_have_no_line_counts() {
        for tool in ["shell", "read", "grep"] {
            let events = map_opencode(json!({
                "hook_event_name": "PostToolUse", "tool_name": tool,
                "tool_input": {"command": "echo sk-secret", "path": "/x/y.rs"}
            }));
            assert_eq!(events[0].meta.lines_added, None, "{tool}");
            assert!(!serde_json::to_string(&events)
                .unwrap()
                .contains("sk-secret"));
            assert!(ai_line_hashes(
                &parse(json!({"hook_event_name": "PostToolUse", "tool_name": tool,
                    "tool_input": {"content": "let secret_value = 1;"}})),
                &hasher()
            )
            .is_empty());
        }
    }

    #[test]
    fn a_run_nobody_prompted_is_only_a_run_start() {
        let events = map_opencode(json!({"hook_event_name": "AgentRunStart", "session_id": "s"}));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::AgentRunStarted);
        assert_eq!(events[0].source, Source::opencode());
    }

    #[test]
    fn a_stop_can_carry_the_usage_the_agent_counted() {
        let input = parse(json!({
            "hook_event_name": "Stop", "session_id": "s",
            "agent_usage": {"model": "claude-sonnet-5-5", "input": 10, "output": 20,
                            "cache_read": 300}
        }));
        let u = input.agent_usage.as_ref().unwrap();
        assert_eq!(u.model.as_deref(), Some("claude-sonnet-5-5"));
        assert_eq!(
            u.tokens(),
            Tokens {
                input: 10,
                output: 20,
                cache_read: 300,
                cache_write: 0
            }
        );
        let events = map_hook(&input, Source::opencode(), Utc::now(), &hasher());
        assert_eq!(events[0].kind, EventKind::AgentRunFinished);
        // Plain Claude Code payloads have none.
        assert!(parse(json!({"hook_event_name": "Stop"}))
            .agent_usage
            .is_none());
    }

    #[test]
    fn session_start_and_unknown_events_emit_nothing() {
        assert!(map(json!({"hook_event_name": "SessionStart", "source": "startup"})).is_empty());
        assert!(map(json!({"hook_event_name": "Notification"})).is_empty());
        assert!(map(json!({})).is_empty());
    }

    #[test]
    fn same_session_gets_same_hash_and_project_comes_from_cwd() {
        let a = map(json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": "/w/proj"}));
        let b = map(json!({"hook_event_name": "Stop", "session_id": "s1", "cwd": "/w/proj"}));
        assert_eq!(a[0].meta.session_hash, b[0].meta.session_hash);
        assert_eq!(a[0].project.as_deref(), Some("proj"));
    }

    #[test]
    fn stdin_decoding_tolerates_boms_and_utf16() {
        let json = r#"{"hook_event_name":"Stop"}"#;
        assert_eq!(decode_stdin(json.as_bytes()), json);
        assert_eq!(decode_stdin(format!("\n{json}\n").as_bytes()), json);

        let mut bom = vec![0xEF, 0xBB, 0xBF];
        bom.extend_from_slice(json.as_bytes());
        assert_eq!(decode_stdin(&bom), json);

        let mut utf16 = vec![0xFF, 0xFE];
        for u in json.encode_utf16() {
            utf16.extend_from_slice(&u.to_le_bytes());
        }
        assert_eq!(decode_stdin(&utf16), json);
        assert!(serde_json::from_str::<HookInput>(&decode_stdin(&utf16)).is_ok());
    }

    #[test]
    fn language_detection() {
        assert_eq!(language_from_path("a/b/c.svelte"), Some("Svelte"));
        assert_eq!(language_from_path("Makefile"), None);
    }

    #[test]
    fn project_falls_back_to_cwd_name() {
        assert_eq!(
            project_from_cwd("/definitely/not/a/repo/myproj").as_deref(),
            Some("myproj")
        );
    }
}
