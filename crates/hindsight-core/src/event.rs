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

    /// A coding agent: a source whose runs, tool calls and commits are the agent's own work.
    pub fn is_agent(&self) -> bool {
        match self {
            Source::ClaudeCode => true,
            Source::Other(name) => name == OPENCODE,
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
    BrowserResearch,
    Commit,
    /// Keyboard or mouse input while an agent app (terminal, editor, Claude) was the focused
    /// window. Carries no detail about what the input was, only that someone was there.
    UserActive,
    /// The agent app stopped being the focused window: the user switched to another app or
    /// minimized it. Closes any open attention window at that moment.
    FocusLost,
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
                | EventKind::BrowserResearch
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
    /// A manual "snapshot" marker (no screen capture, ever).
    Snapshot,
}

/// Privacy-safe event metadata. There is deliberately **no** field that can hold prompt
/// text, code, file contents or file paths. Unknown fields are rejected on deserialize
/// so a buggy producer cannot smuggle content through.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EventMeta {
    /// Length (in chars) of the text this event is about.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub text_len: Option<u32>,
    /// Share of the text that was typed rather than pasted, 0..=1000 (per mille).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub typed_permille: Option<u16>,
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
    /// apart), how many the agent wrote with its editing tools, and how many it didn't (you
    /// wrote or reworked them). Worked out on your computer from keyed line hashes; only the
    /// two counts travel.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub agent_lines: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub own_lines: Option<u32>,
}

/// Longest Byte answer or note, in characters.
pub const MAX_CHECKIN_TEXT_CHARS: usize = 4_000;
/// Longest git branch name, in characters.
pub const MAX_BRANCH_CHARS: usize = 120;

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
    pub fn is_human_signal(&self) -> bool {
        self.kind.is_human_signal() && !(self.kind == EventKind::Commit && self.source.is_agent())
    }

    /// Something you *did* to the work, not just a sign you were there: a prompt, an edit,
    /// a review, an answer to Byte, research, your own commit. Keyboard and mouse input
    /// ([`EventKind::UserActive`]) only shows presence: scrolling the agent's output or
    /// wiggling the mouse keeps the attention window open, but can't earn time on its own
    /// for long (see [`crate::attention::AttentionConfig::contribution_within`]).
    pub fn is_contribution(&self) -> bool {
        self.is_human_signal() && self.kind != EventKind::UserActive
    }

    /// Text may only travel as a Byte answer or note, and only up to
    /// [`MAX_CHECKIN_TEXT_CHARS`]; a branch name and commit hash only on commits and
    /// snapshots; a model name only on a finished run. Checked by the daemon before storing
    /// and by the server before accepting.
    pub fn check_text(&self) -> Result<(), &'static str> {
        self.check_git_fields()?;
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

    fn check_git_fields(&self) -> Result<(), &'static str> {
        let m = &self.meta;
        if (m.agent_lines.is_some() || m.own_lines.is_some()) && self.kind != EventKind::Commit {
            return Err("only commits may say who wrote their lines");
        }
        if m.git_branch.is_none() && m.commit_hash.is_none() {
            return Ok(());
        }
        let is_commit_or_snapshot = self.kind == EventKind::Commit
            || (self.kind == EventKind::CheckinAnswered
                && m.checkin_kind == Some(CheckinKind::Snapshot));
        if !is_commit_or_snapshot {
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
        snap.meta.own_lines = Some(1);
        assert!(snap.check_text().is_err());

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
            BrowserResearch,
            Commit,
        ] {
            assert_ne!(k.is_human_signal(), k.is_agent_signal(), "{k:?}");
        }
    }
}
