//! Maps Claude Code hook payloads (JSON on stdin) to Hindsight events.
//!
//! Field names follow the Claude Code hooks documentation
//! (<https://code.claude.com/docs/en/hooks>): every hook receives `session_id`, `cwd` and
//! `hook_event_name`; `UserPromptSubmit` adds `prompt`; `PostToolUse` adds `tool_name`,
//! `tool_input`, `tool_response`, `tool_use_id` and optionally `duration_ms`;
//! `PostToolUseFailure` (a call that failed) has the same but `error` and `is_interrupt`
//! instead of `tool_response`; `Stop` adds `stop_hook_active` and `last_assistant_message`;
//! `SessionStart` adds `source`, `model`.
//!
//! The OpenCode plugin (`adapters/opencode`) sends the same payloads, with OpenCode's tool
//! names and field spellings (`edit` and `oldString`, `patch` and `patchText`), adds
//! `AgentRunStart` for runs nobody prompted, and puts the run's token counts in `agent_usage`
//! on `Stop`, since OpenCode keeps no transcript file.
//!
//! Zed's own agent has no hooks: `zed_agent` reads its saved threads and builds the same
//! payloads from them, with Zed's tool names (`edit_file` with `edits` of `old_text` and
//! `new_text`, `write_file` with `content`).
//!
//! Codex's hooks use Claude Code's event and field names, with its own tools (`apply_patch`,
//! whose `tool_input.command` is a `*** Begin Patch` patch) and two events Claude Code
//! lacks: `Interrupt` when you stop a run, and `PostModelRequest` with each model request's
//! `token_usage` (see `codex`). A subagent's events carry its `agent_id`.
//!
//! **Privacy:** the prompt, file paths, file contents and tool output are read only to
//! compute a length, a line count or a keyed hash. None of them is stored. A failed call's
//! `error` is never read. On `Stop` the session transcript (or the usage the agent reports)
//! is read for its token counts and model id, and on `Stop` and each prompt for when you
//! stopped the agent (Esc fires no hook); nothing else in it is kept.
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
    // PostToolUse and PostToolUseFailure. A failure's `error` (the command's output) is
    // never read: it isn't a field here.
    pub tool_name: Option<String>,
    pub tool_input: Option<Value>,
    pub duration_ms: Option<u64>,
    // PostToolUseFailure: the call was aborted rather than failing on its own.
    pub is_interrupt: Option<bool>,
    // Every hook: where Claude Code keeps the session transcript (read on Stop for tokens).
    pub transcript_path: Option<String>,
    // Stop, from agents with no transcript to read (the OpenCode plugin): the run's usage.
    pub agent_usage: Option<ReportedUsage>,
    // Codex: set on the events of a subagent, which the agent started, not you.
    pub agent_id: Option<String>,
    // Codex: the turn (one prompt's run) an event belongs to.
    pub turn_id: Option<String>,
    // Codex's PostModelRequest: what that one request used (see `codex::usage`).
    pub token_usage: Option<Value>,
    // Codex sends the model on every event, Claude Code on SessionStart.
    pub model: Option<String>,
    // Codex's Stop: the agent's last message, of which only the length is kept.
    #[serde(
        default,
        rename = "last_assistant_message",
        deserialize_with = "char_count"
    )]
    pub last_message_chars: Option<u64>,
    /// Claude Code was started headless (`claude -p`), so nobody typed its prompts into a
    /// session. Set by `emit` from the environment (see [`is_headless`]), never from the
    /// payload: whoever writes the payload must not be able to claim a prompt was typed.
    #[serde(skip)]
    pub headless: bool,
}

/// Whether a Claude Code hook runs under a headless session, from the two environment
/// variables Claude Code sets for its hooks.
///
/// `CLAUDE_CODE_SESSION_ATTENDED` is `1` in an interactive session and `0` under
/// `claude -p`, and Claude Code sets it itself whatever the parent environment held, so it
/// can't be faked from outside. Agent SDK apps (`sdk-ts`, `sdk-py`, such as Zed's Claude
/// Code agent over ACP, and T3 Code, which names itself `t3-code`) also report `0`, but a
/// person may be typing into them, so those entrypoints still count. `CLAUDE_CODE_ENTRYPOINT`
/// alone can be inherited from the parent environment, so it decides only when `ATTENDED`
/// is missing (Claude Code versions before it), and then only `sdk-cli`, the entrypoint
/// `claude -p` reports, means headless.
pub fn is_headless(attended: Option<&str>, entrypoint: Option<&str>) -> bool {
    match attended {
        Some("0") => !matches!(entrypoint, Some("sdk-ts" | "sdk-py" | "t3-code")),
        Some(_) => false,
        None => entrypoint == Some("sdk-cli"),
    }
}

/// A text field read only for its length: the text itself is dropped as soon as it's read.
fn char_count<'de, D: serde::Deserializer<'de>>(d: D) -> Result<Option<u64>, D::Error> {
    let text: Option<String> = Option::deserialize(d)?;
    Ok(text.map(|t| t.chars().count() as u64))
}

/// Token use an agent counted itself over a run. Numbers and the model id only.
#[derive(Debug, Default, Deserialize)]
pub struct ReportedUsage {
    pub model: Option<String>,
    /// Characters of text the agent showed during the run, if it counted them.
    #[serde(default)]
    pub reply_chars: Option<u64>,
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

/// Project name for a working directory: the git repo's directory name, falling back to
/// the working directory's own name. A linked worktree is named after the repo it was made
/// from, so work done in agents' throwaway worktrees counts toward the project.
pub fn project_from_cwd(cwd: &str) -> Option<String> {
    crate::git::project_name(Path::new(cwd))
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
        "sh" | "bash" | "zsh" => "Shell",
        // The rest of what the Zed extension listens to (adapters/zed/extension.toml): a
        // language it reports in but that isn't named here is counted with no language.
        // Ambiguous extensions (.m, .v, .d, .pl for Prolog) are left out.
        "astro" => "Astro",
        "less" => "LESS",
        "erb" => "ERB",
        "scala" | "sc" => "Scala",
        "groovy" | "gradle" => "Groovy",
        "kts" => "Kotlin",
        "fs" | "fsi" | "fsx" => "F#",
        "dart" => "Dart",
        "ex" | "exs" => "Elixir",
        "heex" => "HEEx",
        "erl" | "hrl" => "Erlang",
        "gleam" => "Gleam",
        "hs" | "lhs" => "Haskell",
        "ml" | "mli" => "OCaml",
        "elm" => "Elm",
        "clj" | "cljs" | "cljc" | "edn" => "Clojure",
        "rkt" => "Racket",
        "scm" | "ss" => "Scheme",
        "el" => "Emacs Lisp",
        "lua" => "Lua",
        "luau" => "Luau",
        "zig" => "Zig",
        "nim" => "Nim",
        "odin" => "Odin",
        "cr" => "Crystal",
        "jl" => "Julia",
        "r" => "R",
        "f" | "f90" | "f95" | "f03" | "f08" => "Fortran",
        "cob" | "cbl" => "COBOL",
        "pl" | "pm" => "Perl",
        "ps1" | "psm1" => "PowerShell",
        "fish" => "Fish",
        "nu" => "Nushell",
        "cmake" => "CMake",
        "nix" => "Nix",
        "hcl" | "tf" | "tfvars" => "HCL",
        "graphql" | "gql" => "GraphQL",
        "prisma" => "Prisma",
        "proto" => "Protocol Buffers",
        "xml" | "xsd" | "xsl" | "svg" => "XML",
        "csv" => "CSV",
        "ini" | "cfg" => "INI",
        "tex" | "sty" | "cls" => "LaTeX",
        "bib" => "BibTeX",
        "typ" => "Typst",
        "rst" => "reStructuredText",
        "adoc" => "AsciiDoc",
        "org" => "Org",
        "sol" => "Solidity",
        "sv" | "svh" => "SystemVerilog",
        "vhd" | "vhdl" => "VHDL",
        "glsl" | "vert" | "frag" => "GLSL",
        "hlsl" => "HLSL",
        "wgsl" => "WGSL",
        "wat" => "WebAssembly",
        "asm" | "s" => "Assembly",
        "gd" => "GDScript",
        "hx" => "Haxe",
        "jsonnet" => "Jsonnet",
        "kdl" => "KDL",
        "ron" => "RON",
        "bzl" | "star" => "Starlark",
        "templ" => "Templ",
        "twig" => "Twig",
        "liquid" => "Liquid",
        "j2" | "jinja" => "Jinja",
        "hbs" | "handlebars" => "Handlebars",
        "pug" => "Pug",
        "haml" => "Haml",
        "slim" => "Slim",
        "ejs" => "EJS",
        "roc" => "Roc",
        "purs" => "PureScript",
        "res" | "resi" => "ReScript",
        "idr" => "Idris",
        "agda" => "Agda",
        "lean" => "Lean",
        "sml" => "Standard ML",
        "adb" | "ads" => "Ada",
        "pas" => "Pascal",
        "pyx" => "Cython",
        "mojo" => "Mojo",
        "awk" => "AWK",
        "qml" => "QML",
        "vala" => "Vala",
        "rego" => "Rego",
        "cue" => "CUE",
        "dhall" => "Dhall",
        "ncl" => "Nickel",
        "thrift" => "Thrift",
        "hurl" => "Hurl",
        "sage" => "SageMath",
        "smk" => "Snakemake",
        "stan" => "Stan",
        "scad" => "OpenSCAD",
        "puml" => "PlantUML",
        "d2" => "D2",
        "dot" | "gv" => "DOT",
        "mmd" => "Mermaid",
        "beancount" => "Beancount",
        "ipynb" => "Jupyter",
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

const NEW_TEXT_KEYS: [&str; 3] = ["new_string", "newString", "new_text"];
const OLD_TEXT_KEYS: [&str; 3] = ["old_string", "oldString", "old_text"];

/// Lines an editing tool call wrote and replaced. `None` where the call doesn't say.
struct EditedLines<'a> {
    added: Option<Vec<&'a str>>,
    removed: Option<Vec<&'a str>>,
}

/// The patch text of a patching tool call: OpenCode's `patch` (`patchText`) or Codex's
/// `apply_patch` (`command`, or the input itself when it's a plain string).
fn patch_text<'a>(tool: &str, input: &'a Value) -> Option<&'a str> {
    match tool.to_ascii_lowercase().as_str() {
        "patch" => str_field(input, "patchText"),
        "apply_patch" => str_field(input, "command").or_else(|| input.as_str()),
        _ => None,
    }
}

/// The added and removed lines of an editing tool call: Claude Code's `Write`, `Edit` and
/// `MultiEdit`, OpenCode's `write`, `edit` and `patch`, Zed's `write_file` and `edit_file`,
/// Codex's `apply_patch`, Gemini CLI's `replace` and `write_file`, and Cursor's `Write` with
/// `edits` (see `cursor`). `None` for any
/// other tool.
fn edited_lines<'a>(tool: &str, input: &'a Value) -> Option<EditedLines<'a>> {
    let lines = |s: &'a str| s.lines().collect::<Vec<_>>();
    let edits = |edits: &'a [Value]| {
        let (mut added, mut removed) = (Vec::new(), Vec::new());
        for e in edits {
            added.extend(str_any(e, &NEW_TEXT_KEYS).map(lines).unwrap_or_default());
            removed.extend(str_any(e, &OLD_TEXT_KEYS).map(lines).unwrap_or_default());
        }
        EditedLines {
            added: Some(added),
            removed: Some(removed),
        }
    };
    match tool.to_ascii_lowercase().as_str() {
        // Cursor's edits: just what each replaced and its new text.
        "write" if input.get("edits").is_some_and(Value::is_array) => input
            .get("edits")
            .and_then(Value::as_array)
            .map(|e| edits(e)),
        "write" | "write_file" | "write_to_file" => Some(EditedLines {
            added: str_field(input, "content").map(lines),
            removed: None,
        }),
        "edit" | "replace" => Some(EditedLines {
            added: str_any(input, &NEW_TEXT_KEYS).map(lines),
            removed: str_any(input, &OLD_TEXT_KEYS).map(lines),
        }),
        // Antigravity's, as `antigravity::translate` shapes them.
        "multiedit" | "edit_file" | "replace_file_content" | "multi_replace_file_content" => input
            .get("edits")
            .and_then(Value::as_array)
            .map(|e| edits(e)),
        "patch" | "apply_patch" => patch_text(tool, input).map(patch_lines),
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

/// The files an editing tool call changed, as it names them (relative to its `cwd`, or
/// absolute): every file of a patch, otherwise its one file. Empty for any other tool.
pub fn edited_paths<'a>(tool: &str, input: &'a Value) -> Vec<&'a str> {
    if edited_lines(tool, input).is_none() {
        return Vec::new();
    }
    if let Some(patch) = patch_text(tool, input) {
        return patch
            .lines()
            .filter_map(|l| {
                let rest = l
                    .strip_prefix("*** Add File")
                    .or_else(|| l.strip_prefix("*** Update File"))
                    .or_else(|| l.strip_prefix("*** Move to"))?;
                let path = rest.trim_start_matches(':').trim();
                (!path.is_empty()).then_some(path)
            })
            .collect();
    }
    str_any(input, &["file_path", "notebook_path", "path"])
        .into_iter()
        .collect()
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
    /// Tokens after the last interrupt (all of them, if there was none).
    pub tokens: Tokens,
    /// Characters of text the agent showed after the last interrupt (see [`reply_chars`]).
    pub reply_chars: u64,
    /// The model of the last assistant message read.
    pub model: Option<String>,
    /// Where the next read should start: just after the last complete line.
    pub next_offset: u64,
    /// Runs you stopped, in order, each with the tokens used since the one before.
    pub interrupts: Vec<Interrupt>,
}

/// A run you stopped (Esc in Claude Code), found in the transcript.
#[derive(Debug, Default, PartialEq)]
pub struct Interrupt {
    /// When you stopped it, from the transcript entry.
    pub at: Option<DateTime<Utc>>,
    pub tokens: Tokens,
    pub reply_chars: u64,
    pub model: Option<String>,
    /// Just after the interrupt's line.
    pub next_offset: u64,
}

/// The entries Claude Code writes when you stop it: Esc while it writes, or while (or
/// instead of) running a tool. Each ends the run, and no hook fires for it.
const INTERRUPT_MARKERS: [&str; 2] = [
    "[Request interrupted by user]",
    "[Request interrupted by user for tool use]",
];

/// A user entry that is exactly an interrupt marker, as Claude Code writes it: one text
/// part. A prompt that quotes the marker is a plain string, or has more parts around it.
fn is_interrupt_entry(v: &Value) -> bool {
    if v.get("type").and_then(Value::as_str) != Some("user")
        || v.get("isSidechain").and_then(Value::as_bool) == Some(true)
    {
        return false;
    }
    let Some(Value::Array(parts)) = v.pointer("/message/content") else {
        return false;
    };
    matches!(parts.as_slice(), [p]
        if p.get("type").and_then(Value::as_str) == Some("text")
            && p.get("text")
                .and_then(Value::as_str)
                .is_some_and(|t| INTERRUPT_MARKERS.contains(&t)))
}

/// The complete lines after `offset`, and where they start. `Err(len)` if the file is
/// shorter than `offset`: it was rewritten (compacted), so reading starts over at its end.
fn transcript_tail(path: &Path, offset: u64) -> std::io::Result<Result<(Vec<u8>, u64), u64>> {
    let mut f = std::fs::File::open(path)?;
    let len = f.metadata()?.len();
    if len < offset {
        return Ok(Err(len));
    }
    let start = offset.max(len.saturating_sub(MAX_TRANSCRIPT_READ));
    f.seek(SeekFrom::Start(start))?;
    let mut buf = Vec::new();
    f.take(len - start).read_to_end(&mut buf)?;
    let complete = buf.iter().rposition(|&b| b == b'\n').map_or(0, |i| i + 1);
    buf.truncate(complete);
    Ok(Ok((buf, start)))
}

/// Sum `message.usage` of assistant entries in the complete lines after `offset`. Claude
/// Code writes one entry per content block, each repeating the message's usage, so entries
/// are counted once per message id. Only numbers and the model id are kept, and how much
/// text the agent showed ([`reply_chars`]), counted, never kept.
///
/// Interrupts split the sum: the tokens before each go with it (see
/// [`TranscriptUsage::interrupts`]). Of an interrupt entry only its timestamp is read.
///
/// With `since`, entries timestamped before it are skipped: on the first read of a session
/// (no offset yet) the transcript can hold usage from before Hindsight tracked the session,
/// or history carried over from a resumed one, which belongs to no run recorded here.
pub fn transcript_usage(
    path: &Path,
    offset: u64,
    since: Option<DateTime<Utc>>,
) -> std::io::Result<TranscriptUsage> {
    Ok(match transcript_tail(path, offset)? {
        Ok((buf, start)) => parse_transcript(&buf, start, since),
        // Rewritten since last time: start over from the end, never re-count.
        Err(len) => TranscriptUsage {
            next_offset: len,
            ..TranscriptUsage::default()
        },
    })
}

/// Like [`transcript_usage`], but `None` unless the new lines hold an interrupt, found
/// without parsing them: cheap enough to run on every prompt.
pub fn transcript_interrupts(
    path: &Path,
    offset: u64,
    since: Option<DateTime<Utc>>,
) -> std::io::Result<Option<TranscriptUsage>> {
    let Ok((buf, start)) = transcript_tail(path, offset)? else {
        return Ok(None);
    };
    let marker = b"[Request interrupted by user";
    if !buf.windows(marker.len()).any(|w| w == marker) {
        return Ok(None);
    }
    Ok(Some(parse_transcript(&buf, start, since)))
}

fn parse_transcript(buf: &[u8], start: u64, since: Option<DateTime<Utc>>) -> TranscriptUsage {
    type PerMessage = HashMap<String, (Tokens, Option<String>)>;
    /// Tokens and model of the messages in `order`, in order, emptying both.
    fn drain(per_message: &mut PerMessage, order: &mut Vec<String>) -> (Tokens, Option<String>) {
        let (mut tokens, mut model) = (Tokens::default(), None);
        for id in order.drain(..) {
            if let Some((t, m)) = per_message.remove(&id) {
                tokens.add(&t);
                if m.is_some() {
                    model = m;
                }
            }
        }
        (tokens, model)
    }
    let mut per_message: PerMessage = HashMap::new();
    let mut order: Vec<String> = Vec::new();
    let mut interrupts = Vec::new();
    let mut chars = 0u64;
    let mut pos = start;
    for (n, line) in buf.split(|&b| b == b'\n').enumerate() {
        pos += line.len() as u64 + 1;
        let Ok(v) = serde_json::from_slice::<Value>(line) else {
            continue;
        };
        let at = v
            .get("timestamp")
            .and_then(Value::as_str)
            .and_then(|s| DateTime::parse_from_rfc3339(s).ok())
            .map(|t| t.with_timezone(&Utc));
        if since.is_some_and(|since| at.is_some_and(|at| at < since)) {
            continue;
        }
        if is_interrupt_entry(&v) {
            let (tokens, model) = drain(&mut per_message, &mut order);
            interrupts.push(Interrupt {
                at,
                tokens,
                reply_chars: std::mem::take(&mut chars),
                model,
                next_offset: pos,
            });
            continue;
        }
        if v.get("type").and_then(Value::as_str) != Some("assistant") {
            continue;
        }
        let Some(msg) = v.get("message") else {
            continue;
        };
        if v.get("isSidechain").and_then(Value::as_bool) != Some(true) {
            chars += reply_chars(msg);
        }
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
    let (tokens, model) = drain(&mut per_message, &mut order);
    TranscriptUsage {
        tokens,
        reply_chars: chars,
        model,
        next_offset: start + buf.len() as u64,
        interrupts,
    }
}

/// Characters of text in an assistant message's content: what the agent showed you, not its
/// thinking or its tool calls. A subagent's messages (`isSidechain`) aren't shown, so the
/// caller leaves them out.
fn reply_chars(msg: &Value) -> u64 {
    match msg.get("content") {
        Some(Value::String(s)) => s.chars().count() as u64,
        Some(Value::Array(parts)) => parts
            .iter()
            .filter(|p| p.get("type").and_then(Value::as_str) == Some("text"))
            .filter_map(|p| p.get("text").and_then(Value::as_str))
            .map(|t| t.chars().count() as u64)
            .sum(),
        _ => 0,
    }
}

/// How old an interrupt may be when the daemon finds it and still be recorded when it
/// happened. Claude Code fires no hook on Esc, so the daemon only finds it at your next
/// prompt (or the session's next `Stop`); that is usually seconds later. An interrupt found
/// later than this is left uncounted rather than dated long after its id was minted, which
/// is what backdated activity looks like (the review tools allow 30 minutes).
pub const MAX_INTERRUPT_AGE_SECS: i64 = 10 * 60;

/// The runs to end, from what a transcript read found.
#[derive(Debug, Default, PartialEq)]
pub struct RunEnds {
    /// Runs you stopped: when, and their tokens, model and reply length.
    pub stopped: Vec<(DateTime<Utc>, Tokens, Option<String>, u64)>,
    /// At a `Stop`: the tokens of the run finishing now. They include those of runs
    /// stopped too long ago to date, so no token goes uncounted.
    pub tokens: Tokens,
    /// At a `Stop`: characters of text the run finishing now showed (see `reply_chars`).
    pub reply_chars: u64,
    pub model: Option<String>,
    /// Where the next read starts; `None` leaves the stored offset as it is.
    pub next_offset: Option<u64>,
}

/// Split a transcript read into runs. At a `Stop` everything read is used up. At a prompt
/// only what the dated interrupts cover is: the rest belongs to a run not finished yet, and
/// is read again at its `Stop`.
pub fn run_ends(u: TranscriptUsage, now: DateTime<Utc>, at_stop: bool) -> RunEnds {
    let oldest = now - chrono::Duration::seconds(MAX_INTERRUPT_AGE_SECS);
    let mut out = RunEnds::default();
    let (mut carry, mut carry_model, mut carry_chars) = (Tokens::default(), None, 0);
    for i in u.interrupts {
        carry.add(&i.tokens);
        carry_chars += i.reply_chars;
        if i.model.is_some() {
            carry_model = i.model;
        }
        if let Some(at) = i.at.filter(|at| *at >= oldest) {
            let tokens = std::mem::take(&mut carry);
            let chars = std::mem::take(&mut carry_chars);
            out.stopped
                .push((at.min(now), tokens, carry_model.take(), chars));
            out.next_offset = Some(i.next_offset);
        }
    }
    if at_stop {
        carry.add(&u.tokens);
        out.tokens = carry;
        out.reply_chars = carry_chars + u.reply_chars;
        out.model = u.model.or(carry_model);
        out.next_offset = Some(u.next_offset);
    }
    out
}

/// Prompts the agent's host submits by itself rather than the user typing them. Only the
/// opening tag is looked at; a prompt with IDE context (`<ide_selection>` ...) is still the
/// user's.
///
/// Claude Code feeds some messages in on its own. T3 Code (which runs Codex and Claude Code)
/// opens every message nobody typed with a line of its own: another thread's agent
/// (`delegate_task`), a scheduled task, or its CLI and tools, e.g.
/// `[T3 Code: scheduled task "abc" sent this prompt, not the user typing in this chat.]`.
/// The whole first line has to match, so typed text can't trip it by accident; faking it
/// would only lose you the prompt.
fn is_automated_prompt(prompt: &str) -> bool {
    const TAGS: [&str; 3] = [
        "<task-notification>",
        "<agent-message",
        "<cross-session-message",
    ];
    let p = prompt.trim_start();
    TAGS.iter().any(|t| p.starts_with(t)) || is_t3_sender_note(p)
}

/// Whether `prompt` opens with T3 Code's note that someone other than the user sent it, or is
/// T3 Code waking an agent because a task it delegated finished (`Delegated task
/// node:delegated-task:... [completed]:`, then the result), which carries no note.
fn is_t3_sender_note(prompt: &str) -> bool {
    let first = prompt.lines().next().unwrap_or_default().trim_end();
    let note = first.starts_with("[T3 Code: ")
        && (first.ends_with(", not the user.]")
            || first.ends_with(" the user typing in this chat.]"));
    note || first.starts_with("Delegated task node:")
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
            // nobody prompted it, so it's no human signal. Neither is a prompt handed to a
            // headless `claude -p`: nobody typed it into a session, and a script can send
            // one every few seconds.
            // A Codex subagent's task is the agent prompting itself.
            if input.headless || input.agent_id.is_some() || is_automated_prompt(prompt) {
                return vec![new_event(EventKind::AgentRunStarted, EventMeta::default())];
            }
            // Claude Code cannot tell us typed-vs-pasted, so that ratio stays unset.
            let prompt_meta = hasher.prompt_meta(prompt, None);
            vec![
                new_event(EventKind::PromptSubmitted, prompt_meta),
                new_event(EventKind::AgentRunStarted, EventMeta::default()),
            ]
        }
        // Claude Code fires PostToolUseFailure, not PostToolUse, for a call that failed.
        Some(name @ ("PostToolUse" | "PostToolUseFailure")) => {
            let failed = name == "PostToolUseFailure";
            let tool = input.tool_name.clone().unwrap_or_default();
            let mut meta = EventMeta {
                tool_name: Some(tool.clone()),
                duration_ms: input.duration_ms,
                tool_failed: failed.then_some(true),
                interrupted: (failed && input.is_interrupt == Some(true)).then_some(true),
                ..EventMeta::default()
            };
            if let Some(ti) = &input.tool_input {
                let path = str_any(ti, &["file_path", "notebook_path", "path"])
                    .or_else(|| patch_text(&tool, ti).and_then(patch_first_path));
                if let Some(p) = path {
                    meta.entity_hash = Some(hasher.hash(p));
                    meta.language = language_from_path(p).map(str::to_string);
                    meta.file_path = input.cwd.as_deref().map(Path::new).and_then(|cwd| {
                        crate::git::project_path(&crate::git::project_root(cwd), cwd, p)
                    });
                }
                // A failed edit changed nothing, so it has no lines to count.
                if !failed {
                    (meta.lines_added, meta.lines_removed) = edit_lines(&tool, ti);
                }
            }
            vec![new_event(EventKind::ToolUsed, meta)]
        }
        Some("Stop") => vec![new_event(EventKind::AgentRunFinished, EventMeta::default())],
        // From Codex: you stopped the run. It ends here, and no `Stop` follows.
        Some("Interrupt") => vec![new_event(
            EventKind::AgentRunFinished,
            EventMeta {
                interrupts: Some(1),
                ..EventMeta::default()
            },
        )],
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

    #[test]
    fn a_runs_reply_is_its_visible_text() {
        let lines = [
            json!({"type": "assistant", "message": {"id": "m1", "usage": {"output_tokens": 9},
                "content": [{"type": "thinking", "thinking": "hidden"},
                            {"type": "text", "text": "Hello"}]}}),
            json!({"type": "assistant", "message": {"id": "m1", "usage": {"output_tokens": 9},
                "content": [{"type": "tool_use", "name": "Edit",
                             "input": {"new_string": "lots of code"}}]}}),
            json!({"type": "assistant", "isSidechain": true,
                "message": {"id": "m2", "usage": {"output_tokens": 1},
                "content": [{"type": "text", "text": "a subagent's report"}]}}),
            json!({"type": "assistant", "message": {"id": "m3", "usage": {"output_tokens": 2},
                "content": [{"type": "text", "text": "All done."}]}}),
        ];
        let buf: String = lines.iter().map(|l| l.to_string() + "\n").collect();
        let u = parse_transcript(buf.as_bytes(), 0, None);
        assert_eq!(u.reply_chars, ("Hello".len() + "All done.".len()) as u64);
        assert_eq!(u.tokens.output, 9 + 1 + 2);
    }

    #[test]
    fn codex_says_only_how_long_its_last_message_was() {
        let input: HookInput = serde_json::from_value(json!({
            "hook_event_name": "Stop", "last_assistant_message": "Fixed the test."
        }))
        .unwrap();
        assert_eq!(input.last_message_chars, Some(15));
    }

    #[test]
    fn an_edit_names_every_file_it_changed() {
        let patch = "*** Begin Patch\n*** Update File: src/a.rs\n@@\n-x\n+y\n*** Add File: b.rs\n+z\n*** Delete File: c.rs\n*** End Patch";
        assert_eq!(
            edited_paths("apply_patch", &json!({"command": patch})),
            ["src/a.rs", "b.rs"]
        );
        let edit = json!({"file_path": "/p/a.rs", "old_string": "a", "new_string": "b"});
        assert_eq!(edited_paths("Edit", &edit), ["/p/a.rs"]);
        // Reading a file changes nothing.
        assert!(edited_paths("Read", &json!({"file_path": "/p/a.rs"})).is_empty());
    }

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
    fn a_failed_tool_call_is_recorded_without_its_error_or_lines() {
        let payload = |is_interrupt: bool| {
            json!({
                "session_id": "s",
                "cwd": "/home/me/proj",
                "hook_event_name": "PostToolUseFailure",
                "tool_name": "Edit",
                "tool_input": {"file_path": "/home/me/proj/src/main.rs",
                    "old_string": "a", "new_string": "fn secret_fn() {}\nmore"},
                "tool_use_id": "toolu_1",
                "error": "Exit code 2\nls: cannot access '/home/me/secret_dir'",
                "is_interrupt": is_interrupt,
                "duration_ms": 20,
                "prompt_id": "p1"
            })
        };
        let events = map(payload(false));
        assert_eq!(events.len(), 1);
        let e = &events[0];
        assert_eq!(e.kind, EventKind::ToolUsed);
        assert_eq!(e.meta.tool_name.as_deref(), Some("Edit"));
        assert_eq!(e.meta.tool_failed, Some(true));
        assert_eq!(e.meta.interrupted, None);
        assert_eq!(e.meta.duration_ms, Some(20));
        assert_eq!(e.meta.language.as_deref(), Some("Rust"));
        // The edit didn't apply: no lines, and none remembered as the agent's.
        assert_eq!((e.meta.lines_added, e.meta.lines_removed), (None, None));
        assert!(ai_line_hashes(&parse(payload(false)), &hasher()).is_empty());
        assert_eq!(e.check_text(), Ok(()));
        let json = serde_json::to_string(&events).unwrap();
        assert_eq!(e.meta.file_path.as_deref(), Some("src/main.rs"));
        for secret in ["secret_dir", "Exit code", "secret_fn", "/home/me"] {
            assert!(!json.contains(secret), "{secret} leaked: {json}");
        }

        let aborted = map(payload(true));
        assert_eq!(aborted[0].meta.interrupted, Some(true));
        // A successful call says nothing about failing.
        let ok = map(
            json!({"hook_event_name": "PostToolUse", "tool_name": "Bash",
            "is_interrupt": true}),
        );
        assert_eq!(
            (ok[0].meta.tool_failed, ok[0].meta.interrupted),
            (None, None)
        );
    }

    fn write_transcript(lines: &[Value]) -> std::path::PathBuf {
        let path =
            std::env::temp_dir().join(format!("hindsight-tx-{}.jsonl", uuid::Uuid::now_v7()));
        let text: String = lines.iter().map(|l| format!("{l}\n")).collect();
        std::fs::write(&path, text).unwrap();
        path
    }
    fn assistant(id: &str, at: &str, out: u64) -> Value {
        json!({"type": "assistant", "timestamp": at, "message": {"id": id,
            "model": "claude-opus-5-5", "content": [{"type": "text", "text": "secret words"}],
            "usage": {"input_tokens": 1, "output_tokens": out}}})
    }
    fn stopped(text: &str, at: &str) -> Value {
        json!({"type": "user", "timestamp": at,
            "message": {"role": "user", "content": [{"type": "text", "text": text}]}})
    }

    #[test]
    fn interrupts_split_the_transcripts_tokens() {
        let path = write_transcript(&[
            json!({"type": "user", "timestamp": "2026-11-27T10:00:00Z",
                "message": {"content": "do the thing"}}),
            assistant("m1", "2026-11-27T10:00:05Z", 10),
            stopped("[Request interrupted by user]", "2026-11-27T10:00:09Z"),
            assistant("m2", "2026-11-27T10:01:00Z", 20),
            stopped(
                "[Request interrupted by user for tool use]",
                "2026-11-27T10:01:30Z",
            ),
            // You typing the marker yourself, a part beside it, or a subagent's: no interrupt.
            json!({"type": "user", "message": {"content": "[Request interrupted by user]"}}),
            json!({"type": "user", "message": {"content": [
                {"type": "text", "text": "[Request interrupted by user]"},
                {"type": "text", "text": "and then"}]}}),
            {
                let mut v = stopped("[Request interrupted by user]", "2026-11-27T10:01:40Z");
                v["isSidechain"] = json!(true);
                v
            },
            assistant("m3", "2026-11-27T10:02:00Z", 30),
        ]);
        let u = transcript_usage(&path, 0, None).unwrap();
        let at = |s: &str| Some(s.parse::<DateTime<Utc>>().unwrap());
        assert_eq!(u.interrupts.len(), 2);
        assert_eq!(u.interrupts[0].at, at("2026-11-27T10:00:09Z"));
        assert_eq!(u.interrupts[0].tokens.output, 10);
        assert_eq!(u.interrupts[1].at, at("2026-11-27T10:01:30Z"));
        assert_eq!(u.interrupts[1].tokens.output, 20);
        assert_eq!(u.tokens.output, 30);
        assert!(u.interrupts[0].next_offset < u.interrupts[1].next_offset);
        assert!(u.interrupts[1].next_offset < u.next_offset);

        // The prompt-time read finds them too, from the same offset.
        let quick = transcript_interrupts(&path, 0, None).unwrap().unwrap();
        assert_eq!(quick, u);
        // And reads nothing when there is no interrupt after the offset.
        let after = u.interrupts[1].next_offset;
        let rest = transcript_interrupts(&path, after, None).unwrap();
        assert!(rest.is_some(), "the quoted markers are still there");
        assert_eq!(rest.unwrap().interrupts, Vec::new());
        assert_eq!(
            transcript_interrupts(&path, u.next_offset, None).unwrap(),
            None
        );
        let _ = std::fs::remove_file(&path);
    }

    #[test]
    fn stopped_runs_are_dated_when_fresh_and_their_tokens_never_lost() {
        let t = |s: &str| s.parse::<DateTime<Utc>>().unwrap();
        let now = t("2026-11-27T12:00:00Z");
        let interrupt = |at: &str, out: u64, next_offset: u64| Interrupt {
            at: Some(t(at)),
            tokens: Tokens {
                output: out,
                ..Tokens::default()
            },
            // As many characters shown as tokens used, to follow both.
            reply_chars: out,
            model: Some("claude-opus-5-5".into()),
            next_offset,
        };
        let read = || TranscriptUsage {
            tokens: Tokens {
                output: 5,
                ..Tokens::default()
            },
            reply_chars: 5,
            model: Some("claude-opus-5-5".into()),
            next_offset: 400,
            interrupts: vec![
                // Esc, then you came back 20 minutes later: too old to date.
                interrupt("2026-11-27T11:30:00Z", 100, 100),
                // Esc a minute ago: dated, with the stale run's tokens too.
                interrupt("2026-11-27T11:59:00Z", 20, 200),
                // Esc again just now.
                interrupt("2026-11-27T11:59:50Z", 3, 300),
            ],
        };
        let ends = run_ends(read(), now, false);
        let stopped: Vec<_> = ends
            .stopped
            .iter()
            .map(|(at, tk, _, chars)| (*at, tk.output, *chars))
            .collect();
        assert_eq!(
            stopped,
            vec![
                (t("2026-11-27T11:59:00Z"), 120, 120),
                (t("2026-11-27T11:59:50Z"), 3, 3)
            ]
        );
        // At a prompt the run still going isn't read: it is read again at its Stop.
        assert_eq!(ends.next_offset, Some(300));
        assert_eq!(ends.tokens, Tokens::default());

        let at_stop = run_ends(read(), now, true);
        assert_eq!(at_stop.stopped.len(), 2);
        assert_eq!(at_stop.tokens.output, 5);
        assert_eq!(at_stop.reply_chars, 5);
        assert_eq!(at_stop.next_offset, Some(400));

        // Only stale interrupts: no run is dated, and their tokens go to the Stop's run.
        let mut old = read();
        old.interrupts.truncate(1);
        let ends = run_ends(old, now, true);
        assert!(ends.stopped.is_empty());
        assert_eq!(ends.tokens.output, 105);
        assert_eq!(ends.reply_chars, 105);
        let mut old = read();
        old.interrupts.truncate(1);
        let ends = run_ends(old, now, false);
        assert_eq!(ends, RunEnds::default(), "a prompt leaves the offset alone");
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
    fn prompts_t3_code_sends_for_you_are_not_human_signals() {
        // T3 Code 0.1.13's notes (`withMessageSenderNote`), as Codex and Claude receive them.
        for note in [
            r#"[T3 Code: the agent in T3 thread "t1" sent this message, not the user.]"#,
            r#"[T3 Code: the agent in T3 thread "t1" on linked environment "e1" sent this message, not the user.]"#,
            r#"[T3 Code: scheduled task "s1" sent this prompt, not the user typing in this chat.]"#,
            "[T3 Code: this message came through T3 Code's tools, not from the user typing in this chat.]",
        ] {
            let prompt = format!("{note}\n\nAdd a function div(a, b) to calc.py.");
            let events = map(json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}));
            let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
            assert_eq!(kinds, vec![EventKind::AgentRunStarted], "{note}");
        }
        // A delegated task finished: T3 Code wakes the agent that delegated it, with no note.
        let wake =
            "Delegated task node:delegated-task:command%3Amcp%3A48ae%3Adelegate-task%3Ac6c7 \
                    (Add docstring to mul in calc.py) in child thread \
                    thread:delegated-task:command%3Amcp%3A48ae [completed]:\nAdded a docstring.";
        let events = map(json!({"hook_event_name": "UserPromptSubmit", "prompt": wake}));
        assert_eq!(events[0].kind, EventKind::AgentRunStarted);
        // What you type in T3 Code arrives as is, and counts; so does typed text that only
        // starts like a note.
        for prompt in [
            "Add a function div(a, b) to calc.py.",
            "[T3 Code: why does this thread say the user?]",
        ] {
            let events = map(json!({"hook_event_name": "UserPromptSubmit", "prompt": prompt}));
            assert_eq!(events[0].kind, EventKind::PromptSubmitted, "{prompt}");
        }
    }

    #[test]
    fn headless_sessions_are_told_apart_by_attended_then_entrypoint() {
        // (attended, entrypoint, headless)
        let cases = [
            (Some("1"), Some("cli"), false),
            (Some("0"), Some("sdk-cli"), true),
            // ATTENDED wins over an entrypoint inherited from the parent environment.
            (Some("0"), Some("cli"), true),
            (Some("0"), Some("claude-vscode"), true),
            (Some("0"), None, true),
            (Some("1"), Some("sdk-cli"), false),
            // Agent SDK apps (Zed over ACP) may have a person typing.
            (Some("0"), Some("sdk-ts"), false),
            (Some("0"), Some("sdk-py"), false),
            // T3 Code runs Claude through the SDK and names its own entrypoint.
            (Some("0"), Some("t3-code"), false),
            (Some("true"), None, false),
            (Some(""), Some("sdk-cli"), false),
            // Older Claude Code without ATTENDED: only `claude -p`'s entrypoint is headless.
            (None, Some("sdk-cli"), true),
            (None, Some("cli"), false),
            (None, Some("sdk-ts"), false),
            (None, None, false),
        ];
        for (attended, entrypoint, headless) in cases {
            assert_eq!(
                is_headless(attended, entrypoint),
                headless,
                "{attended:?} {entrypoint:?}"
            );
        }
    }

    #[test]
    fn a_payload_cannot_claim_to_be_headless_or_not() {
        let input = parse(json!({"hook_event_name": "UserPromptSubmit",
            "prompt": "fix the bug", "headless": true}));
        assert!(!input.headless);
        let input = parse(json!({"hook_event_name": "UserPromptSubmit",
            "prompt": "fix the bug", "headless": false}));
        assert!(!input.headless);
    }

    #[test]
    fn a_headless_prompt_starts_a_run_but_is_not_a_human_signal() {
        let mut input = parse(json!({"hook_event_name": "UserPromptSubmit",
            "session_id": "s", "prompt": "refactor the whole parser for me please"}));
        input.headless = true;
        let events = map_hook(&input, Source::ClaudeCode, Utc::now(), &hasher());
        let kinds: Vec<_> = events.iter().map(|e| e.kind).collect();
        assert_eq!(kinds, vec![EventKind::AgentRunStarted]);
        // Tool use and the finished run are still recorded, as Unattended agent work.
        input.hook_event_name = Some("Stop".into());
        let events = map_hook(&input, Source::ClaudeCode, Utc::now(), &hasher());
        assert_eq!(events[0].kind, EventKind::AgentRunFinished);
    }

    #[test]
    fn post_tool_use_edit_counts_lines_and_names_the_file() {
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
        assert_eq!(m.file_path.as_deref(), Some("src/main.rs"));
        let json = serde_json::to_string(&events).unwrap();
        assert!(!json.contains("/home/me"));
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
        // The file is named inside its project, never by where the project is.
        assert_eq!(m.file_path.as_deref(), Some("src/private_module.rs"));
        let json = serde_json::to_string(&events).unwrap();
        for secret in ["hunter2", "/home/me", "ses_secret123"] {
            assert!(!json.contains(secret), "{secret}");
        }
    }

    #[test]
    fn a_file_outside_the_project_is_not_named() {
        let events = map(json!({
            "cwd": "/home/me/proj",
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": {"file_path": "/home/me/.ssh/id_ed25519"}
        }));
        assert!(events[0].meta.entity_hash.is_some());
        assert_eq!(events[0].meta.file_path, None);
        // A relative path is taken from the working directory.
        let events = map(json!({
            "cwd": "/home/me/proj",
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": {"file_path": "docs/notes.md"}
        }));
        assert_eq!(events[0].meta.file_path.as_deref(), Some("docs/notes.md"));
        // An agent started at the top of the drive has no project to name files in.
        let events = map(json!({
            "cwd": "/",
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": {"file_path": "/etc/passwd"}
        }));
        assert_eq!(events[0].meta.file_path, None);
    }

    #[test]
    fn opencode_write_counts_lines_and_names_the_language() {
        let w = map_opencode(json!({
            "hook_event_name": "PostToolUse", "tool_name": "write",
            "tool_input": {"path": "/a.py", "content": "x\ny\nz\n"}
        }));
        assert_eq!(w[0].meta.lines_added, Some(3));
        assert_eq!(w[0].meta.lines_removed, None);
        assert_eq!(w[0].meta.language.as_deref(), Some("Python"));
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
    fn zed_edit_file_and_write_file_count_lines() {
        let events = map_hook(
            &parse(json!({
                "hook_event_name": "PostToolUse", "tool_name": "edit_file",
                "tool_input": {"path": "/p/src/lib.rs", "edits": [
                    {"old_text": "a", "new_text": "b\nlet zed_wrote_this = 1;"},
                    {"old_text": "c\nd", "new_text": ""}
                ]}
            })),
            Source::zed_agent(),
            Utc::now(),
            &hasher(),
        );
        let m = &events[0].meta;
        assert_eq!((m.lines_added, m.lines_removed), (Some(2), Some(3)));
        assert_eq!(m.language.as_deref(), Some("Rust"));
        let w = map(json!({
            "hook_event_name": "PostToolUse", "tool_name": "write_file",
            "tool_input": {"path": "/a.py", "content": "x\ny\n"}
        }));
        assert_eq!(w[0].meta.lines_added, Some(2));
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
        // Languages the Zed extension reports in, not only the common ones.
        assert_eq!(language_from_path("C:\\mathclub\\Main.HS"), Some("Haskell"));
        assert_eq!(language_from_path("notes/paper.tex"), Some("LaTeX"));
        assert_eq!(language_from_path("src/x.m"), None);
    }

    #[test]
    fn project_falls_back_to_cwd_name() {
        assert_eq!(
            project_from_cwd("/definitely/not/a/repo/myproj").as_deref(),
            Some("myproj")
        );
    }

    #[test]
    fn a_worktree_is_named_after_the_repo_it_came_from() {
        let dir = std::env::temp_dir().join(format!("hindsight-proj-{}", uuid::Uuid::now_v7()));
        let main = dir.join("shipped-game");
        let admin = main.join(".git/worktrees/calm-heron");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        let wt = dir.join("calm-heron");
        std::fs::create_dir_all(wt.join("src")).unwrap();
        let admin_path = admin.to_string_lossy().replace('\\', "/");
        std::fs::write(wt.join(".git"), format!("gitdir: {admin_path}\n")).unwrap();

        for cwd in [&wt, &wt.join("src"), &main] {
            assert_eq!(
                project_from_cwd(&cwd.to_string_lossy()).as_deref(),
                Some("shipped-game")
            );
        }
        // Hook events from the worktree carry the repo's name, and a file inside it is
        // still named relative to the worktree, never by where it is.
        let events = map(json!({
            "cwd": wt.to_string_lossy(),
            "hook_event_name": "PostToolUse",
            "tool_name": "Read",
            "tool_input": {"file_path": wt.join("src/lib.rs").to_string_lossy()}
        }));
        assert_eq!(events[0].project.as_deref(), Some("shipped-game"));
        assert_eq!(events[0].meta.file_path.as_deref(), Some("src/lib.rs"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn codex(v: Value) -> Vec<Event> {
        map_hook(&parse(v), Source::codex(), Utc::now(), &hasher())
    }

    #[test]
    fn codex_patches_are_counted_like_opencodes() {
        let patch = "*** Begin Patch\n*** Update File: src/lib.rs\n@@\n-fn old_name() {}\n+fn new_name() {}\n+fn another_one() {}\n*** End Patch";
        let payload = json!({
            "hook_event_name": "PostToolUse", "session_id": "thr_1", "turn_id": "t1",
            "tool_name": "apply_patch", "tool_input": {"command": patch},
            "tool_response": "Success", "model": "gpt-6.2-sol"
        });
        let events = codex(payload.clone());
        assert_eq!(events.len(), 1);
        let m = &events[0].meta;
        assert_eq!(events[0].source, Source::codex());
        assert_eq!(m.tool_name.as_deref(), Some("apply_patch"));
        assert_eq!((m.lines_added, m.lines_removed), (Some(2), Some(1)));
        assert_eq!(m.language.as_deref(), Some("Rust"));
        assert_eq!(m.entity_hash, Some(hasher().hash("src/lib.rs")));
        assert_eq!(ai_line_hashes(&parse(payload), &hasher()).len(), 2);

        // A shell command's `command` is no patch.
        let shell = codex(json!({
            "hook_event_name": "PostToolUse", "tool_name": "Bash",
            "tool_input": {"command": "*** Add File: x.rs\n+not really"}
        }));
        assert_eq!(shell[0].meta.lines_added, None);
        assert_eq!(shell[0].meta.entity_hash, None);
    }

    #[test]
    fn stopping_codex_ends_the_run_as_interrupted() {
        let events = codex(json!({
            "hook_event_name": "Interrupt", "session_id": "thr_1", "turn_id": "t1"
        }));
        assert_eq!(events.len(), 1);
        assert_eq!(events[0].kind, EventKind::AgentRunFinished);
        assert_eq!(events[0].meta.interrupts, Some(1));
        // Model requests carry only tokens, added up elsewhere.
        assert!(codex(json!({"hook_event_name": "PostModelRequest",
            "token_usage": {"input_tokens": 5}}))
        .is_empty());
    }

    #[test]
    fn a_codex_subagents_task_is_not_your_prompt() {
        let kinds = |v| codex(v).iter().map(|e| e.kind).collect::<Vec<_>>();
        assert_eq!(
            kinds(json!({"hook_event_name": "UserPromptSubmit", "prompt": "fix the bug"})),
            [EventKind::PromptSubmitted, EventKind::AgentRunStarted]
        );
        assert_eq!(
            kinds(
                json!({"hook_event_name": "UserPromptSubmit", "prompt": "check the tests",
                "agent_id": "agent_7"})
            ),
            [EventKind::AgentRunStarted]
        );
    }
}
