//! The Hindsight event schema.
//!
//! # Privacy rule
//! Events never contain prompt text, code, file paths or anything captured automatically.
//! [`EventMeta`] is a closed struct: lengths, a typed-vs-pasted ratio and hashes. Use
//! [`crate::privacy::Hasher`] to build those values from raw text.
//!
//! The one exception is [`EventMeta::checkin_text`]: what you deliberately wrote to Byte
//! (an answer or a note). It is allowed only on check-in events, see [`Event::check_text`].
//! A git branch name ([`EventMeta::git_branch`]) may ride on commits and snapshots, so a
//! snapshot can say where in the repo you were; it is checked by the same function.

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

/// Current event schema version. Bump when the serialized shape changes.
pub const SCHEMA_VERSION: u16 = 1;

/// The name OpenCode's events carry in [`Source::Other`].
pub const OPENCODE: &str = "opencode";
/// The name the events of Zed's own agent (its agent panel) carry in [`Source::Other`].
pub const ZED_AGENT: &str = "zed-agent";
/// The name Codex's events carry in [`Source::Other`]: its CLI, desktop app and editor
/// extension, which all share one hooks file.
pub const CODEX: &str = "codex";
/// The name the events of Cursor's agent carry in [`Source::Other`]. Typing in Cursor is
/// [`Source::Editor`], like any editor with the extension.
pub const CURSOR_AGENT: &str = "cursor-agent";
/// The name the events of Antigravity's agent carry in [`Source::Other`].
pub const ANTIGRAVITY_AGENT: &str = "antigravity-agent";
/// The name Gemini CLI's events carry in [`Source::Other`]. Antigravity shares its `~/.gemini`
/// folder but is a different agent with a different name.
pub const GEMINI_CLI: &str = "gemini-cli";

/// The name the events of GitHub Copilot's agent carry in [`Source::Other`]: agent mode in
/// VS Code and the Copilot CLI, which share one hooks format. Typing in VS Code is
/// [`Source::Editor`].
pub const COPILOT: &str = "copilot";

/// The agents that travel as [`Source::Other`].
const OTHER_AGENTS: [&str; 7] = [
    OPENCODE,
    ZED_AGENT,
    CODEX,
    CURSOR_AGENT,
    ANTIGRAVITY_AGENT,
    COPILOT,
    GEMINI_CLI,
];

/// What produced the event.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Source {
    ClaudeCode,
    Editor,
    Desktop,
    Daemon,
    Browser,
    /// The git `post-commit` hook the daemon installs.
    Git,
    Other(String),
}

impl Source {
    /// Parse a CLI `--source` value (`claude-code`, `claude_code`, ...).
    pub fn parse(s: &str) -> Source {
        match s.trim().to_ascii_lowercase().replace('_', "-").as_str() {
            "claude-code" => Source::ClaudeCode,
            "opencode" | "open-code" => Source::opencode(),
            "zed-agent" => Source::zed_agent(),
            "codex" => Source::codex(),
            "cursor-agent" => Source::cursor_agent(),
            "antigravity-agent" => Source::antigravity_agent(),
            "gemini-cli" => Source::gemini_cli(),
            "copilot" => Source::copilot(),
            "editor" => Source::Editor,
            "desktop" => Source::Desktop,
            "daemon" => Source::Daemon,
            "browser" => Source::Browser,
            "git" => Source::Git,
            other => Source::Other(other.to_string()),
        }
    }

    /// OpenCode. It travels as `Other("opencode")`, so a server that predates it still
    /// accepts its events and the hash chain keeps verifying.
    pub fn opencode() -> Source {
        Source::Other(OPENCODE.into())
    }

    /// Zed's own agent. Like OpenCode, it travels as `Other`.
    pub fn zed_agent() -> Source {
        Source::Other(ZED_AGENT.into())
    }

    /// Codex. Like OpenCode, it travels as `Other`.
    pub fn codex() -> Source {
        Source::Other(CODEX.into())
    }

    /// Cursor's agent. Like OpenCode, it travels as `Other`.
    pub fn cursor_agent() -> Source {
        Source::Other(CURSOR_AGENT.into())
    }

    /// Antigravity's agent. Like OpenCode, it travels as `Other`.
    pub fn antigravity_agent() -> Source {
        Source::Other(ANTIGRAVITY_AGENT.into())
    }

    /// Gemini CLI. Like OpenCode, it travels as `Other`.
    pub fn gemini_cli() -> Source {
        Source::Other(GEMINI_CLI.into())
    }

    /// GitHub Copilot's agent. Like OpenCode, it travels as `Other`.
    pub fn copilot() -> Source {
        Source::Other(COPILOT.into())
    }

    /// A coding agent: a source whose runs, tool calls and commits are the agent's own work.
    pub fn is_agent(&self) -> bool {
        match self {
            Source::ClaudeCode => true,
            Source::Other(name) => OTHER_AGENTS.contains(&name.as_str()),
            _ => false,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EventKind {
    PromptSubmitted,
    AgentRunStarted,
    AgentRunFinished,
    ToolUsed,
    EditorActivity,
    DiffReviewed,
    CheckinAnswered,
    /// Research in a browser, from a WakaTime browser plugin. No longer recorded or counted:
    /// visiting a site says nothing about working on the project. Still parsed, so events
    /// recorded before can be read.
    BrowserResearch,
    Commit,
    /// Keyboard or mouse input while an agent app (terminal, editor, Claude) was the focused
    /// window. Carries no detail about what the input was, only that someone was there.
    UserActive,
    /// The agent app stopped being the focused window: the user switched to another app or
    /// minimized it. Closes any open attention window at that moment.
    FocusLost,
    /// The server's receipt for an upload, recorded the moment it arrived
    /// ([`EventMeta::receipt`]). Everything sealed after it was recorded later: see
    /// [`crate::receipt`]. Neither a human nor an agent signal.
    Receipt,
}

impl EventKind {
    /// Signals that prove a human is present and paying attention.
    pub fn is_human_signal(self) -> bool {
        matches!(
            self,
            EventKind::PromptSubmitted
                | EventKind::EditorActivity
                | EventKind::DiffReviewed
                | EventKind::CheckinAnswered
                | EventKind::Commit
                | EventKind::UserActive
        )
    }

    /// Signals produced by an AI agent working on its own.
    pub fn is_agent_signal(self) -> bool {
        matches!(
            self,
            EventKind::AgentRunStarted | EventKind::AgentRunFinished | EventKind::ToolUsed
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckinKind {
    /// Answer to one of Byte's questions.
    Question,
    /// A free-form note the user chose to write.
    Note,
    /// A manual "snapshot" marker. The event never carries its picture; the daemon uploads
    /// that separately, for its owner alone (`/api/v1/snapshots`), and only when picture
    /// uploads are on. It may carry a commitment to it ([`EventMeta::evidence_hash`]).
    Snapshot,
}

/// Privacy-safe event metadata. There is deliberately **no** field that can hold prompt
/// text, code or file contents. A file's path travels only inside its project
/// ([`Self::file_path`]). Unknown fields are rejected on deserialize so a buggy producer
/// cannot smuggle content through.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventMeta {
    /// Length (in chars) of the text this event is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_len: Option<u32>,
    /// Share of the text that was typed rather than pasted, 0..=1000 (per mille).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_permille: Option<u16>,
    /// Editor edits only: of the keystrokes typed, how many only deleted (Backspace,
    /// Delete, deleting a word), counted as keystrokes are (a held key a few times). A
    /// count, never what was deleted. Absent from editor integrations that predate it.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub deleted_keys: Option<u32>,
    /// Keyed blake3 hash (hex) of the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub content_hash: Option<String>,
    /// Name of the tool used (e.g. `Edit`, `Bash`).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_name: Option<String>,
    /// Keyed hash of the agent session id.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub session_hash: Option<String>,
    /// Keyed hash of the entity (file path, URL) the event touched.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub entity_hash: Option<String>,
    /// The file the event touched, relative to its project's root (`src/lib.rs`), with `/`
    /// between folders. Only on tool calls and editor events, and only for a file inside
    /// the project: a path outside it is never sent. Reviewers see how long you spent in
    /// each file. See [`Event::check_file_path`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub file_path: Option<String>,
    /// Programming language, if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub language: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_added: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub lines_removed: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin_kind: Option<CheckinKind>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub duration_ms: Option<u64>,
    /// Tool calls only: the call failed (a command exited non-zero, an edit didn't apply).
    /// Never why: the error message stays on your computer. See [`Event::check_text`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub tool_failed: Option<bool>,
    /// Failed tool calls only: the call was aborted rather than failing on its own. Claude
    /// Code aborts calls itself too, so this is no sign of you.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupted: Option<bool>,
    /// Finished agent runs only: how many times you stopped the agent (Esc in Claude Code)
    /// to end this run. See [`Event::is_interrupt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub interrupts: Option<u32>,
    /// What you wrote to Byte: the text of an answer or a note. Uploaded so it's part of
    /// your history; only you can read it back. Never prompt text or code: it is only
    /// allowed on [`EventKind::CheckinAnswered`] events of kind `question` or `note`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub checkin_text: Option<String>,
    /// Model that answered (e.g. `claude-opus-5-5`). Only on [`EventKind::AgentRunFinished`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub model: Option<String>,
    /// Tokens used by the agent run that just finished: uncached input, output, input read
    /// from the prompt cache and input written to it. Counts only, never content.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub input_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub output_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_read_tokens: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cache_write_tokens: Option<u64>,
    /// Finished agent runs only: how many characters of text the agent showed you during the
    /// run (its replies, not its hidden thinking or what its tools wrote), so reading them
    /// can be credited for as long as that takes. A count, never the text.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reply_len: Option<u32>,
    /// Branch checked out, on commits and snapshots only. See [`Event::check_text`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git_branch: Option<String>,
    /// Abbreviated commit hash (hex), on commits and snapshots only.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub commit_hash: Option<String>,
    /// Files changed by a commit, or uncommitted files at a snapshot.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub files_changed: Option<u32>,
    /// Commits only: of the lines the commit adds to code files (lines long enough to tell
    /// apart), how many you typed in an editor with the Hindsight extension
    /// ([`Self::typed_lines`]) and how many you didn't (`agent_lines`: the agent wrote them,
    /// with its editing tools or its shell, or they were pasted or generated). Worked out on
    /// your computer from keyed line hashes; only the counts travel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_lines: Option<u32>,
    /// Superseded by [`Self::typed_lines`]: commits recorded before it counted every line
    /// the agent's editing tools didn't write as yours, which credited you with lines the
    /// agent wrote through its shell. Still accepted so old events parse; ignored in
    /// rollups.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_lines: Option<u32>,
    /// Commits only: added lines you typed yourself. Set together with `agent_lines`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_lines: Option<u32>,
    /// The app you were in (`VS Code`, `Zed`, `Terminal`), on input, focus and editor
    /// events only. Always one of the names in [`crate::app`], never the raw app name.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app: Option<String>,
    /// Snapshots only: `blake3(salt || picture)` (hex), a commitment to the picture taken
    /// with the snapshot. The salt and the picture stay on your computer; the hash reveals
    /// nothing about the picture until you choose to show both. See [`crate::evidence`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub evidence_hash: Option<String>,
    /// Receipts only: the server's receipt for an upload, as it sent it (the time it issued
    /// it and a keyed hash). See [`crate::receipt`].
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub receipt: Option<String>,
}

/// Longest Byte answer or note, in characters.
pub const MAX_CHECKIN_TEXT_CHARS: usize = 4_000;
/// Longest git branch name, in characters.
pub const MAX_BRANCH_CHARS: usize = 120;
/// Longest file path inside a project, in characters.
pub const MAX_FILE_PATH_CHARS: usize = 512;

/// Whether `path` is a path inside a project as [`EventMeta::file_path`] holds it: relative,
/// `/` between folders, no `.` or `..` and no empty folder names, no drive, no control
/// characters or backslashes, at most [`MAX_FILE_PATH_CHARS`].
pub fn is_project_path(path: &str) -> bool {
    let count = path.chars().count();
    let first = path.split('/').next().unwrap_or_default();
    let is_drive = first.len() == 2 && first.ends_with(':');
    (1..=MAX_FILE_PATH_CHARS).contains(&count)
        && !is_drive
        && !path.chars().any(|c| c.is_control() || c == '\\')
        && path.split('/').all(|p| !matches!(p, "" | "." | ".."))
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Event {
    pub schema_version: u16,
    pub id: Uuid,
    /// Serialized as unix milliseconds.
    #[serde(with = "chrono::serde::ts_milliseconds")]
    pub ts: DateTime<Utc>,
    pub source: Source,
    pub kind: EventKind,
    /// Project name (usually the git repo root's directory name), if known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub project: Option<String>,
    #[serde(default)]
    pub meta: EventMeta,
}

impl Event {
    /// New event stamped with the current schema version and a fresh UUIDv7.
    pub fn new(ts: DateTime<Utc>, source: Source, kind: EventKind) -> Self {
        Event {
            schema_version: SCHEMA_VERSION,
            id: Uuid::now_v7(),
            ts,
            source,
            kind,
            project: None,
            meta: EventMeta::default(),
        }
    }

    pub fn with_project(mut self, project: Option<String>) -> Self {
        self.project = project;
        self
    }

    pub fn with_meta(mut self, meta: EventMeta) -> Self {
        self.meta = meta;
        self
    }

    /// A sign a person is at the computer. Like [`EventKind::is_human_signal`], except a
    /// commit the agent made (the git hook records it with the agent's source, such as
    /// `claude_code`) is not.
    /// An interrupt also is: the agent's run ended because you stopped it.
    pub fn is_human_signal(&self) -> bool {
        let agents_commit = self.kind == EventKind::Commit && self.source.is_agent();
        (self.kind.is_human_signal() && !agents_commit) || self.is_interrupt()
    }

    /// A run you ended by stopping the agent: you were watching closely enough to see it
    /// going the wrong way. Claude Code fires no hook when you press Esc, so the daemon
    /// finds the interrupt in the session transcript and records the run's end, dated when
    /// you pressed it.
    pub fn is_interrupt(&self) -> bool {
        self.kind == EventKind::AgentRunFinished && self.meta.interrupts.is_some_and(|n| n > 0)
    }

    /// Something you *did* to the work, not just a sign you were there: a prompt, an edit,
    /// a review, an answer to Byte, your own commit. Keyboard and mouse input
    /// ([`EventKind::UserActive`]) only shows presence: scrolling the agent's output or
    /// wiggling the mouse keeps the attention window open, but can't earn time on its own
    /// for long (see [`crate::attention::AttentionConfig::contribution_within`]).
    pub fn is_contribution(&self) -> bool {
        self.is_human_signal() && self.kind != EventKind::UserActive
    }

    /// Text may only travel as a Byte answer or note, and only up to
    /// [`MAX_CHECKIN_TEXT_CHARS`]; a branch name and commit hash only on commits and
    /// snapshots; a model name only on a finished run; an app's name only on input and
    /// editor events, and only a name from [`crate::app`]; a tool call's outcome only on a
    /// tool call, and interrupts only on a finished run; a picture's commitment only on a
    /// snapshot, and only as a hash; a receipt only on a receipt, which carries nothing
    /// else. Checked by the daemon before storing and by the server before accepting.
    pub fn check_text(&self) -> Result<(), &'static str> {
        self.check_git_fields()?;
        self.check_receipt()?;
        self.check_file_path()?;
        let m = &self.meta;
        if (m.tool_failed.is_some() || m.interrupted.is_some()) && self.kind != EventKind::ToolUsed
        {
            return Err("only tool calls may say whether they failed");
        }
        if m.interrupted.is_some() && m.tool_failed != Some(true) {
            return Err("only a failed tool call may say it was aborted");
        }
        if m.interrupts.is_some() && self.kind != EventKind::AgentRunFinished {
            return Err("only a finished agent run may count interrupts");
        }
        if m.reply_len.is_some() && self.kind != EventKind::AgentRunFinished {
            return Err("only a finished agent run may say how long its reply was");
        }
        if let Some(hash) = &m.evidence_hash {
            if !self.is_snapshot() || !crate::evidence::is_hash(hash) {
                return Err("only a snapshot may carry an evidence hash, as 64 hex characters");
            }
        }
        if let Some(app) = &self.meta.app {
            let ok_kind = matches!(
                self.kind,
                EventKind::UserActive
                    | EventKind::FocusLost
                    | EventKind::EditorActivity
                    | EventKind::DiffReviewed
            );
            if !ok_kind || !crate::app::is_known(app) {
                return Err("an app may only be a known app's name on input or editor events");
            }
        }
        if let Some(model) = &self.meta.model {
            let ok_chars = model
                .chars()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, '-' | '.' | '_' | '[' | ']'));
            if self.kind != EventKind::AgentRunFinished || model.len() > 64 || !ok_chars {
                return Err("a model name may only be a short id on a finished agent run");
            }
        }
        let Some(text) = &self.meta.checkin_text else {
            return Ok(());
        };
        let is_answer_or_note = self.kind == EventKind::CheckinAnswered
            && matches!(
                self.meta.checkin_kind,
                Some(CheckinKind::Question | CheckinKind::Note)
            );
        if !is_answer_or_note {
            return Err("only Byte answers and notes may carry text");
        }
        if text.chars().count() > MAX_CHECKIN_TEXT_CHARS {
            return Err("text is too long (max 4000 characters)");
        }
        Ok(())
    }

    /// A file's path only on tool calls and editor events, and only inside its project
    /// ([`is_project_path`]).
    fn check_file_path(&self) -> Result<(), &'static str> {
        let Some(path) = &self.meta.file_path else {
            return Ok(());
        };
        let ok_kind = matches!(
            self.kind,
            EventKind::ToolUsed | EventKind::EditorActivity | EventKind::DiffReviewed
        );
        if !ok_kind {
            return Err("only tool calls and editor events may name a file");
        }
        if !is_project_path(path) {
            return Err("a file path must be relative to its project, with / between folders");
        }
        Ok(())
    }

    /// A snapshot marker ([`CheckinKind::Snapshot`]).
    pub fn is_snapshot(&self) -> bool {
        self.kind == EventKind::CheckinAnswered
            && self.meta.checkin_kind == Some(CheckinKind::Snapshot)
    }

    fn check_receipt(&self) -> Result<(), &'static str> {
        let is_receipt = self.kind == EventKind::Receipt;
        match &self.meta.receipt {
            None if is_receipt => Err("a receipt event must carry its receipt"),
            None => Ok(()),
            Some(_) if !is_receipt => Err("only a receipt event may carry a receipt"),
            Some(r) if !crate::receipt::is_receipt(r) => Err("a receipt must be a time and a hash"),
            Some(_) => {
                let bare = EventMeta {
                    receipt: None,
                    ..self.meta.clone()
                };
                if bare != EventMeta::default() || self.project.is_some() {
                    return Err("a receipt event carries nothing but its receipt");
                }
                Ok(())
            }
        }
    }

    fn check_git_fields(&self) -> Result<(), &'static str> {
        let m = &self.meta;
        let says_who = m.agent_lines.is_some() || m.own_lines.is_some() || m.typed_lines.is_some();
        if says_who && self.kind != EventKind::Commit {
            return Err("only commits may say who wrote their lines");
        }
        if m.git_branch.is_none() && m.commit_hash.is_none() {
            return Ok(());
        }
        if !(self.kind == EventKind::Commit || self.is_snapshot()) {
            return Err("only commits and snapshots may carry a branch or commit hash");
        }
        if let Some(b) = &m.git_branch {
            if b.chars().count() > MAX_BRANCH_CHARS || b.chars().any(char::is_control) {
                return Err("branch name is too long or has control characters");
            }
        }
        if let Some(h) = &m.commit_hash {
            if !(4..=40).contains(&h.len()) || !h.chars().all(|c| c.is_ascii_hexdigit()) {
                return Err("commit hash must be 4 to 40 hex characters");
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn roundtrip() {
        let e = Event::new(Utc::now(), Source::ClaudeCode, EventKind::ToolUsed);
        let json = serde_json::to_string(&e).unwrap();
        let back: Event = serde_json::from_str(&json).unwrap();
        assert_eq!(e.id, back.id);
        assert_eq!(e.schema_version, SCHEMA_VERSION);
        // ts is unix millis
        let v: serde_json::Value = serde_json::from_str(&json).unwrap();
        assert!(v["ts"].is_i64());
    }

    #[test]
    fn a_receipt_rides_only_on_a_receipt_event_which_carries_nothing_else() {
        let token = format!("1795000000000.{}", "a".repeat(64));
        let mut e = Event::new(Utc::now(), Source::Daemon, EventKind::Receipt);
        assert!(
            e.check_text().is_err(),
            "a receipt event without its receipt"
        );
        e.meta.receipt = Some(token.clone());
        assert_eq!(e.check_text(), Ok(()));

        let mut shapeless = e.clone();
        shapeless.meta.receipt = Some("my secret prompt".into());
        assert!(shapeless.check_text().is_err());
        let mut more = e.clone();
        more.meta.text_len = Some(5);
        assert!(more.check_text().is_err());
        let mut with_project = e.clone();
        with_project.project = Some("hindsight".into());
        assert!(with_project.check_text().is_err());

        let mut elsewhere = Event::new(Utc::now(), Source::Daemon, EventKind::UserActive);
        elsewhere.meta.receipt = Some(token);
        assert!(elsewhere.check_text().is_err());
        assert!(!EventKind::Receipt.is_human_signal() && !EventKind::Receipt.is_agent_signal());
    }

    #[test]
    fn meta_rejects_unknown_fields() {
        let bad = r#"{"text_len":3,"prompt":"hello"}"#;
        assert!(serde_json::from_str::<EventMeta>(bad).is_err());
    }

    #[test]
    fn only_byte_answers_and_notes_may_carry_text() {
        let with_text = |kind: EventKind, checkin: Option<CheckinKind>, text: &str| {
            let mut e = Event::new(Utc::now(), Source::Desktop, kind);
            e.meta.checkin_kind = checkin;
            e.meta.checkin_text = Some(text.into());
            e
        };
        let answer = with_text(
            EventKind::CheckinAnswered,
            Some(CheckinKind::Question),
            "fixing sync",
        );
        assert_eq!(answer.check_text(), Ok(()));
        let note = with_text(EventKind::CheckinAnswered, Some(CheckinKind::Note), "hi");
        assert_eq!(note.check_text(), Ok(()));

        // A prompt, a snapshot or a check-in without a kind can't smuggle text.
        assert!(with_text(EventKind::PromptSubmitted, None, "secret")
            .check_text()
            .is_err());
        let snapshot = with_text(EventKind::CheckinAnswered, Some(CheckinKind::Snapshot), "x");
        assert!(snapshot.check_text().is_err());
        assert!(with_text(EventKind::CheckinAnswered, None, "x")
            .check_text()
            .is_err());

        let long = "é".repeat(MAX_CHECKIN_TEXT_CHARS + 1);
        let too_long = with_text(EventKind::CheckinAnswered, Some(CheckinKind::Note), &long);
        assert!(too_long.check_text().is_err());

        // No text is always fine.
        let plain = Event::new(Utc::now(), Source::ClaudeCode, EventKind::PromptSubmitted);
        assert_eq!(plain.check_text(), Ok(()));
    }

    #[test]
    fn source_parse() {
        assert_eq!(Source::parse("claude-code"), Source::ClaudeCode);
        assert_eq!(Source::parse("Claude_Code"), Source::ClaudeCode);
        assert_eq!(Source::parse("zed"), Source::Other("zed".into()));
        assert_eq!(Source::parse("git"), Source::Git);
        assert_eq!(Source::parse("opencode"), Source::opencode());
        assert_eq!(Source::parse("OpenCode"), Source::opencode());
        assert_eq!(Source::parse("open_code"), Source::opencode());
        assert_eq!(Source::parse("zed_agent"), Source::zed_agent());
        assert!(Source::zed_agent().is_agent());
        assert_eq!(Source::parse("codex"), Source::codex());
        assert_eq!(Source::parse("cursor_agent"), Source::cursor_agent());
        assert_eq!(
            Source::parse("antigravity-agent"),
            Source::antigravity_agent()
        );
        assert_eq!(Source::parse("gemini_cli"), Source::gemini_cli());
        assert_eq!(Source::parse("Gemini-CLI"), Source::gemini_cli());
        // Antigravity shares Gemini CLI's folder, not its name.
        assert_ne!(Source::gemini_cli(), Source::antigravity_agent());
        for agent in [
            Source::codex(),
            Source::cursor_agent(),
            Source::antigravity_agent(),
            Source::gemini_cli(),
            Source::copilot(),
        ] {
            assert!(agent.is_agent());
        }
        assert_eq!(Source::parse("Copilot"), Source::copilot());
        // An editor reporting from Copilot's own window isn't the agent.
        assert!(!Source::parse("copilot-chat").is_agent());
        // Typing in Cursor comes from the editor extension: it's you, not the agent.
        assert!(!Source::parse("cursor").is_agent());
    }

    #[test]
    fn opencode_uses_the_other_source_every_server_accepts() {
        // The daemon's connection check matches this text in the stored JSON.
        assert_eq!(
            serde_json::to_string(&Source::opencode()).unwrap(),
            "{\"other\":\"opencode\"}"
        );
        assert!(Source::opencode().is_agent());
        assert!(!Source::Other("zed".into()).is_agent());
    }

    #[test]
    fn only_a_snapshot_carries_an_evidence_hash_and_only_a_hash() {
        let hash = crate::evidence::commit(&[1; crate::evidence::SALT_BYTES], b"picture");
        let mut snap = Event::new(Utc::now(), Source::Desktop, EventKind::CheckinAnswered);
        snap.meta.checkin_kind = Some(CheckinKind::Snapshot);
        snap.meta.evidence_hash = Some(hash.clone());
        assert_eq!(snap.check_text(), Ok(()));

        let mut note = snap.clone();
        note.meta.checkin_kind = Some(CheckinKind::Note);
        assert!(note.check_text().is_err());
        let mut prompt = Event::new(Utc::now(), Source::ClaudeCode, EventKind::PromptSubmitted);
        prompt.meta.evidence_hash = Some(hash);
        assert!(prompt.check_text().is_err());

        // A field that takes 64 characters must not carry anything but a hash.
        snap.meta.evidence_hash = Some(format!("{:<64}", "some words in the hash"));
        assert!(snap.check_text().is_err());
        snap.meta.evidence_hash = Some("ab".repeat(16));
        assert!(snap.check_text().is_err());
    }

    #[test]
    fn git_fields_only_on_commits_and_snapshots() {
        let mut commit = Event::new(Utc::now(), Source::Git, EventKind::Commit);
        commit.meta.git_branch = Some("main".into());
        commit.meta.commit_hash = Some("9f3c2ab".into());
        assert_eq!(commit.check_text(), Ok(()));

        let mut snap = Event::new(Utc::now(), Source::Desktop, EventKind::CheckinAnswered);
        snap.meta.checkin_kind = Some(CheckinKind::Snapshot);
        snap.meta.git_branch = Some("feature/x".into());
        assert_eq!(snap.check_text(), Ok(()));

        let mut prompt = Event::new(Utc::now(), Source::ClaudeCode, EventKind::PromptSubmitted);
        prompt.meta.git_branch = Some("sneaky text".into());
        assert!(prompt.check_text().is_err());

        commit.meta.agent_lines = Some(12);
        commit.meta.own_lines = Some(30);
        assert_eq!(commit.check_text(), Ok(()));
        commit.meta.typed_lines = Some(30);
        assert_eq!(commit.check_text(), Ok(()));
        snap.meta.own_lines = Some(1);
        assert!(snap.check_text().is_err());
        snap.meta.own_lines = None;
        snap.meta.typed_lines = Some(1);
        assert!(snap.check_text().is_err());
        snap.meta.typed_lines = None;

        commit.meta.commit_hash = Some("not hex!".into());
        assert!(commit.check_text().is_err());
        commit.meta.commit_hash = None;
        commit.meta.git_branch = Some("x".repeat(MAX_BRANCH_CHARS + 1));
        assert!(commit.check_text().is_err());
    }

    #[test]
    fn a_commit_the_agent_made_is_not_a_human_signal() {
        let mine = Event::new(Utc::now(), Source::Git, EventKind::Commit);
        let agents = Event::new(Utc::now(), Source::ClaudeCode, EventKind::Commit);
        assert!(mine.is_human_signal());
        assert!(!agents.is_human_signal());
        let opencodes = Event::new(Utc::now(), Source::opencode(), EventKind::Commit);
        assert!(!opencodes.is_human_signal());
        // Other kinds from an agent source are unaffected.
        let prompt = Event::new(Utc::now(), Source::opencode(), EventKind::PromptSubmitted);
        assert!(prompt.is_human_signal());
    }

    #[test]
    fn model_only_on_finished_runs() {
        let mut fin = Event::new(Utc::now(), Source::ClaudeCode, EventKind::AgentRunFinished);
        fin.meta.model = Some("claude-opus-5-5".into());
        fin.meta.output_tokens = Some(120);
        assert_eq!(fin.check_text(), Ok(()));
        fin.meta.model = Some("a model with spaces".into());
        assert!(fin.check_text().is_err());
        let mut tool = Event::new(Utc::now(), Source::ClaudeCode, EventKind::ToolUsed);
        tool.meta.model = Some("claude-opus-5-5".into());
        assert!(tool.check_text().is_err());
    }

    #[test]
    fn app_only_on_input_and_editor_events_and_only_known_names() {
        let mut input = Event::new(Utc::now(), Source::Daemon, EventKind::UserActive);
        input.meta.app = Some("VS Code".into());
        assert_eq!(input.check_text(), Ok(()));
        input.meta.app = Some("Secret Project - Notes".into());
        assert!(input.check_text().is_err());
        let mut prompt = Event::new(Utc::now(), Source::ClaudeCode, EventKind::PromptSubmitted);
        prompt.meta.app = Some("VS Code".into());
        assert!(prompt.check_text().is_err());
    }

    #[test]
    fn a_tool_calls_outcome_only_on_tool_calls_and_interrupts_only_on_finished_runs() {
        let mut failed = Event::new(Utc::now(), Source::ClaudeCode, EventKind::ToolUsed);
        failed.meta.tool_failed = Some(true);
        assert_eq!(failed.check_text(), Ok(()));
        failed.meta.interrupted = Some(true);
        assert_eq!(failed.check_text(), Ok(()));
        // Aborted only makes sense for a call that failed.
        failed.meta.tool_failed = None;
        assert!(failed.check_text().is_err());

        let mut prompt = Event::new(Utc::now(), Source::ClaudeCode, EventKind::PromptSubmitted);
        prompt.meta.tool_failed = Some(true);
        assert!(prompt.check_text().is_err());

        let mut fin = Event::new(Utc::now(), Source::ClaudeCode, EventKind::AgentRunFinished);
        fin.meta.interrupts = Some(1);
        assert_eq!(fin.check_text(), Ok(()));
        let mut tool = Event::new(Utc::now(), Source::ClaudeCode, EventKind::ToolUsed);
        tool.meta.interrupts = Some(1);
        assert!(tool.check_text().is_err());
    }

    #[test]
    fn stopping_the_agent_is_a_human_signal_and_its_failures_are_not() {
        let mut fin = Event::new(Utc::now(), Source::ClaudeCode, EventKind::AgentRunFinished);
        assert!(!fin.is_human_signal());
        fin.meta.interrupts = Some(0);
        assert!(!fin.is_interrupt());
        fin.meta.interrupts = Some(1);
        assert!(fin.is_interrupt());
        assert!(fin.is_human_signal());
        assert!(fin.is_contribution());

        let mut aborted = Event::new(Utc::now(), Source::ClaudeCode, EventKind::ToolUsed);
        aborted.meta.tool_failed = Some(true);
        aborted.meta.interrupted = Some(true);
        assert!(!aborted.is_human_signal());
    }

    #[test]
    fn human_and_agent_signals_are_disjoint() {
        use EventKind::*;
        for k in [
            PromptSubmitted,
            AgentRunStarted,
            AgentRunFinished,
            ToolUsed,
            EditorActivity,
            DiffReviewed,
            CheckinAnswered,
            Commit,
        ] {
            assert_ne!(k.is_human_signal(), k.is_agent_signal(), "{k:?}");
        }
    }

    #[test]
    fn file_paths_stay_inside_the_project() {
        let with = |kind, path: &str| {
            let mut e = Event::new(Utc::now(), Source::ClaudeCode, kind);
            e.meta.file_path = Some(path.into());
            e.check_text()
        };
        for ok in [
            "src/lib.rs",
            "README.md",
            ".github/workflows/ci.yml",
            "a b/c:d.txt",
        ] {
            assert_eq!(with(EventKind::ToolUsed, ok), Ok(()), "{ok}");
        }
        assert!(with(EventKind::EditorActivity, "src/lib.rs").is_ok());
        assert!(with(EventKind::DiffReviewed, "src/lib.rs").is_ok());
        for bad in [
            "",
            "/etc/passwd",
            "C:/Users/me/x.rs",
            "c:",
            "src\\lib.rs",
            "../secrets.txt",
            "src/../../x",
            "./src/lib.rs",
            "src//lib.rs",
            "src/",
            "src/\nlib.rs",
        ] {
            assert!(with(EventKind::ToolUsed, bad).is_err(), "{bad:?}");
        }
        assert!(with(EventKind::ToolUsed, &"a".repeat(MAX_FILE_PATH_CHARS)).is_ok());
        assert!(with(EventKind::ToolUsed, &"a".repeat(MAX_FILE_PATH_CHARS + 1)).is_err());
        assert!(with(EventKind::PromptSubmitted, "src/lib.rs").is_err());
        assert!(with(EventKind::Commit, "src/lib.rs").is_err());
    }

    #[test]
    fn browser_research_counts_for_nothing() {
        let e = Event::new(Utc::now(), Source::Browser, EventKind::BrowserResearch);
        assert!(!e.is_human_signal());
        assert!(!e.is_contribution());
        assert!(!e.kind.is_agent_signal());
    }
}
