//! Git: repo roots, the `post-commit` hook that records commits, and where you were in the
//! repo when you took a snapshot.
//!
//! **Privacy:** only counts, the branch name and the abbreviated commit hash are recorded.
//! Commit messages are never read. A commit's added lines are read on this computer only to
//! hash them and count how many you typed (file names only to skip lockfiles); the lines,
//! hashes and names are never stored or uploaded.

use std::path::{Path, PathBuf};
use std::process::Command;

use anyhow::{Context, Result};
use chrono::{DateTime, Utc};
use hindsight_core::{Event, EventKind, EventMeta, Source};

/// Comment line that marks a hook file as ours.
pub const HOOK_MARKER: &str = "# hindsight-git-hook";

/// The nearest ancestor of `dir` that holds `.git` (a directory, or a file in worktrees).
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .take(40)
        .find(|p| p.join(".git").exists())
        .map(Path::to_path_buf)
}

fn git(root: &Path) -> Command {
    let mut cmd = Command::new("git");
    cmd.arg("-C").arg(root);
    #[cfg(windows)]
    {
        use std::os::windows::process::CommandExt;
        const CREATE_NO_WINDOW: u32 = 0x0800_0000;
        cmd.creation_flags(CREATE_NO_WINDOW);
    }
    cmd
}

/// Run git in `root`; trimmed stdout on success.
fn run(root: &Path, args: &[&str]) -> Option<String> {
    let out = git(root).args(args).output().ok()?;
    out.status
        .success()
        .then(|| String::from_utf8_lossy(&out.stdout).trim().to_string())
}

/// Branch (`None` when detached) and abbreviated hash of `HEAD`.
pub fn head(root: &Path) -> (Option<String>, Option<String>) {
    let branch = run(root, &["rev-parse", "--abbrev-ref", "HEAD"]).filter(|b| b != "HEAD");
    let commit = run(root, &["rev-parse", "--short", "HEAD"]);
    (branch, commit)
}

/// Whether a rebase is replaying commits in `root`. Git runs `post-commit` for every commit
/// a rebase re-applies, but each was recorded when it was first made: counting the replays
/// would add commits and lines nobody just wrote, every one of them a sign you were there.
pub fn rebasing(root: &Path) -> bool {
    ["rebase-merge", "rebase-apply"].iter().any(|d| {
        // `--git-path` also finds a linked worktree's own rebase state.
        run(root, &["rev-parse", "--git-path", d]).is_some_and(|p| root.join(p).is_dir())
    })
}

/// Files with uncommitted changes (including untracked ones).
pub fn dirty_files(root: &Path) -> Option<u32> {
    let out = run(root, &["status", "--porcelain"])?;
    Some(u32::try_from(out.lines().count()).unwrap_or(u32::MAX))
}

/// `" 3 files changed, 10 insertions(+), 2 deletions(-)"` -> (3, 10, 2).
pub fn parse_shortstat(s: &str) -> (u32, u32, u32) {
    let (mut files, mut added, mut removed) = (0, 0, 0);
    for part in s.split(',') {
        let mut words = part.split_whitespace();
        let (Some(n), Some(what)) = (words.next(), words.next()) else {
            continue;
        };
        let Ok(n) = n.parse::<u32>() else { continue };
        if what.starts_with("file") {
            files = n;
        } else if what.starts_with("insertion") {
            added = n;
        } else if what.starts_with("deletion") {
            removed = n;
        }
    }
    (files, added, removed)
}

/// The agent whose shell this process runs in, if any: Claude Code sets `CLAUDECODE`,
/// OpenCode sets `OPENCODE_SESSION_ID` for its shell tool, Codex sets `CODEX_TOOL_CALL_ID`
/// for each command it runs, and Cursor's agent sets `CURSOR_AGENT=1` for its commands (in
/// the editor and in the CLI; terminals you open in Cursor don't get it, seen in Cursor
/// 3.32's code), and Antigravity's agent sets `ANTIGRAVITY_CONVERSATION_ID` for its commands
/// (`agy` 1.5.20; per conversation, like OpenCode's session id), and Copilot's agent sets
/// `COPILOT_AGENT_SESSION_ID` for its commands (VS Code 1.149). A commit made there is the
/// agent's, not yours.
///
/// OpenCode's plain `OPENCODE` is no sign: a terminal you open in OpenCode, or anything
/// started from it, can inherit that from OpenCode's own environment, and a commit you type
/// there is yours. Only the agent's command gets the session id.
pub fn agent_from_env(is_set: impl Fn(&str) -> bool) -> Option<Source> {
    if is_set("CLAUDECODE") {
        Some(Source::ClaudeCode)
    } else if is_set("OPENCODE_SESSION_ID") {
        Some(Source::opencode())
    } else if is_set("CODEX_TOOL_CALL_ID") {
        // Not `CODEX_THREAD_ID` or `CODEX_SESSION_ID`, which name the session and could
        // reach a terminal you open from Codex: only the agent's own commands get a call id.
        Some(Source::codex())
    } else if is_set("CURSOR_AGENT") {
        Some(Source::cursor_agent())
    } else if is_set("ANTIGRAVITY_CONVERSATION_ID") {
        Some(Source::antigravity_agent())
    } else if is_set("COPILOT_AGENT_SESSION_ID") {
        // Not `COPILOT_CLI`, `COPILOT_HOME` and the like, which Copilot's hooks and its
        // runtime carry too: only the agent's own commands get a session id.
        Some(Source::copilot())
    } else {
        None
    }
}

/// The commit just made in `root`, as an event. `agent` is the agent that made it (see
/// [`agent_from_env`]); its commits don't count as a sign you were there.
pub fn commit_event(root: &Path, now: DateTime<Utc>, agent: Option<Source>) -> Event {
    let (branch, commit) = head(root);
    let stat = run(root, &["show", "--shortstat", "--format=", "HEAD"]).unwrap_or_default();
    let (files, added, removed) = parse_shortstat(&stat);
    let meta = EventMeta {
        git_branch: branch.map(|b| {
            b.chars()
                .take(hindsight_core::event::MAX_BRANCH_CHARS)
                .collect()
        }),
        commit_hash: commit,
        files_changed: Some(files),
        lines_added: Some(added),
        lines_removed: Some(removed),
        ..EventMeta::default()
    };
    Event::new(now, agent.unwrap_or(Source::Git), EventKind::Commit)
        .with_project(crate::hook::project_from_cwd(&root.to_string_lossy()))
        .with_meta(meta)
}

/// Most added lines looked at in one commit; past that it's a vendored or generated drop.
const MAX_ATTRIBUTED_LINES: usize = 50_000;

/// Whether lines added to `path` say anything about who wrote the code: a source file, not
/// a lockfile or minified bundle.
fn is_authored_file(path: &str) -> bool {
    let name = path.rsplit('/').next().unwrap_or(path).to_ascii_lowercase();
    let generated = name.ends_with(".lock")
        || name.ends_with("-lock.json")
        || name.ends_with("-lock.yaml")
        || name.ends_with(".min.js")
        || name.ends_with(".min.css");
    !generated && crate::hook::language_from_path(&name).is_some()
}

/// The lines a `git show --unified=0` diff adds to authored files, normalized like
/// kept-code tracking ([`crate::hook::tracked_line`]); short lines are left out.
pub fn parse_added_lines(diff: &str) -> Vec<&str> {
    let mut out = Vec::new();
    let mut counting = false;
    for line in diff.lines() {
        if let Some(path) = line.strip_prefix("+++ ") {
            let path = path.trim().trim_matches('"');
            counting = path != "/dev/null" && is_authored_file(path);
        } else if line.starts_with("diff ") || line.starts_with("--- ") {
            continue;
        } else if let Some(added) = line.strip_prefix('+') {
            if counting {
                out.extend(crate::hook::tracked_line(added));
                if out.len() >= MAX_ATTRIBUTED_LINES {
                    break;
                }
            }
        }
    }
    out
}

/// The tracked lines `HEAD` adds to authored files, read here and never stored. `None` for
/// a merge (its lines were written on another branch) or when git fails.
pub fn added_lines(root: &Path) -> Option<Vec<String>> {
    if run(root, &["rev-parse", "-q", "--verify", "HEAD^2"]).is_some() {
        return None;
    }
    let out = git(root)
        .args([
            "show",
            "--format=",
            "--unified=0",
            "--no-color",
            "--no-ext-diff",
            "--no-renames",
            "HEAD",
        ])
        .output()
        .ok()?;
    if !out.status.success() {
        return None;
    }
    let diff = String::from_utf8_lossy(&out.stdout);
    Some(
        parse_added_lines(&diff)
            .into_iter()
            .map(String::from)
            .collect(),
    )
}

/// Every tracked file of the repo, as absolute paths.
pub fn tracked_files(root: &Path) -> Vec<PathBuf> {
    let Ok(out) = git(root).args(["ls-files", "-z"]).output() else {
        return Vec::new();
    };
    if !out.status.success() {
        return Vec::new();
    }
    out.stdout
        .split(|&b| b == 0)
        .filter(|p| !p.is_empty())
        .map(|p| root.join(String::from_utf8_lossy(p).as_ref()))
        .collect()
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HookState {
    /// Our hook is in place.
    Installed,
    /// The repo already has its own `post-commit` hook; we leave it alone.
    Foreign,
    /// No hook yet.
    Missing,
    /// Hooks live elsewhere (`core.hooksPath`) or `.git` isn't a plain directory.
    Unavailable,
}

fn hook_path(root: &Path) -> Option<PathBuf> {
    let git_dir = root.join(".git");
    git_dir
        .is_dir()
        .then(|| git_dir.join("hooks").join("post-commit"))
}

pub fn hook_state(root: &Path) -> HookState {
    let Some(path) = hook_path(root) else {
        return HookState::Unavailable;
    };
    match std::fs::read_to_string(&path) {
        Ok(s) if s.contains(HOOK_MARKER) => HookState::Installed,
        Ok(_) => HookState::Foreign,
        Err(_)
            if run(root, &["config", "--get", "core.hooksPath"]).is_some_and(|p| !p.is_empty()) =>
        {
            HookState::Unavailable
        }
        Err(_) => HookState::Missing,
    }
}

/// The hook script. It calls this daemon binary, falling back to whatever is on `PATH`.
pub fn hook_script(exe: &Path) -> String {
    let exe = exe
        .to_string_lossy()
        .replace('\\', "/")
        .replace('\'', "'\\''");
    format!(
        "#!/bin/sh\n\
         {HOOK_MARKER}\n\
         # Added by Hindsight: records that you committed (time, project, branch, line counts).\n\
         # No code, diffs, file names or commit messages are read. Delete this file to stop.\n\
         exe='{exe}'\n\
         [ -x \"$exe\" ] || exe=hindsight-daemon\n\
         \"$exe\" git-hook >/dev/null 2>&1 || true\n"
    )
}

/// Install the hook unless the repo has its own. Returns the state afterwards.
pub fn install_hook(root: &Path, exe: &Path) -> Result<HookState> {
    let state = hook_state(root);
    if state != HookState::Missing {
        return Ok(state);
    }
    let path = hook_path(root).context("no .git directory")?;
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    std::fs::write(&path, hook_script(exe))
        .with_context(|| format!("writing {}", path.display()))?;
    #[cfg(unix)]
    {
        use std::os::unix::fs::PermissionsExt;
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755))?;
    }
    Ok(HookState::Installed)
}

/// Set `HINDSIGHT_GIT_HOOK=off` to never install the hook automatically.
pub fn auto_install_enabled() -> bool {
    !std::env::var("HINDSIGHT_GIT_HOOK").is_ok_and(|v| v.eq_ignore_ascii_case("off"))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_agent_that_owns_the_shell_made_the_commit() {
        let with = |names: &'static [&'static str]| move |n: &str| names.contains(&n);
        assert_eq!(agent_from_env(with(&[])), None);
        assert_eq!(
            agent_from_env(with(&["CLAUDECODE"])),
            Some(Source::ClaudeCode)
        );
        // OpenCode's shell tool.
        assert_eq!(
            agent_from_env(with(&["OPENCODE", "OPENCODE_SESSION_ID"])),
            Some(Source::opencode())
        );
        // A terminal you opened in OpenCode: you made the commit.
        assert_eq!(
            agent_from_env(with(&["OPENCODE", "OPENCODE_TERMINAL"])),
            None
        );
        assert_eq!(agent_from_env(with(&["OPENCODE"])), None);
        // Claude Code started from inside an OpenCode terminal is still Claude Code.
        assert_eq!(
            agent_from_env(with(&["OPENCODE", "OPENCODE_TERMINAL", "CLAUDECODE"])),
            Some(Source::ClaudeCode)
        );
        // Codex's command, as seen in `codex exec` 0.172; a terminal that only carries the
        // session's ids is yours.
        assert_eq!(
            agent_from_env(with(&[
                "CODEX_THREAD_ID",
                "CODEX_SESSION_ID",
                "CODEX_TOOL_CALL_ID"
            ])),
            Some(Source::codex())
        );
        assert_eq!(
            agent_from_env(with(&["CODEX_THREAD_ID", "CODEX_SESSION_ID"])),
            None
        );
        // Cursor's agent's command, as seen in Cursor 3.32; its hooks and your terminals
        // carry `CURSOR_VERSION` and the like, but not `CURSOR_AGENT`.
        assert_eq!(
            agent_from_env(with(&[
                "CURSOR_AGENT",
                "CURSOR_CONVERSATION_ID",
                "CURSOR_REQUEST_ID"
            ])),
            Some(Source::cursor_agent())
        );
        assert_eq!(
            agent_from_env(with(&["CURSOR_VERSION", "CURSOR_PROJECT_DIR"])),
            None
        );
        // Antigravity's agent's command, as seen in `agy` 1.5.20; the IDE's own terminals
        // carry only the IDE's variables.
        assert_eq!(
            agent_from_env(with(&[
                "ANTIGRAVITY_AGENT",
                "ANTIGRAVITY_CONVERSATION_ID",
                "ANTIGRAVITY_TRAJECTORY_ID"
            ])),
            Some(Source::antigravity_agent())
        );
        assert_eq!(agent_from_env(with(&["ANTIGRAVITY_VSCODE_HOST"])), None);
        // Copilot's agent's command, as seen in VS Code 1.149 (the Copilot CLI's runtime sets
        // the same); its hooks' environment has the other `COPILOT_*` variables, not this one.
        assert_eq!(
            agent_from_env(with(&[
                "COPILOT_AGENT_SESSION_ID",
                "COPILOT_CLI",
                "COPILOT_ASKPASS_ENDPOINT"
            ])),
            Some(Source::copilot())
        );
        assert_eq!(
            agent_from_env(with(&[
                "COPILOT_CLI",
                "COPILOT_HOME",
                "COPILOT_HOOK_DEPTH",
                "COPILOT_PROJECT_DIR"
            ])),
            None
        );
    }

    #[test]
    fn shortstat_parses_every_shape() {
        assert_eq!(
            parse_shortstat(" 3 files changed, 10 insertions(+), 2 deletions(-)"),
            (3, 10, 2)
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 1 insertion(+)"),
            (1, 1, 0)
        );
        assert_eq!(
            parse_shortstat(" 1 file changed, 4 deletions(-)"),
            (1, 0, 4)
        );
        assert_eq!(parse_shortstat(""), (0, 0, 0));
    }

    #[test]
    fn added_lines_come_from_source_files_only() {
        let diff = "\
diff --git a/src/main.rs b/src/main.rs
--- a/src/main.rs
+++ b/src/main.rs
@@ -1,0 +2,3 @@
+fn handwritten_helper() -> u32 {
+    }
+let value = handwritten_helper();
-let removed_line_here = 1;
diff --git a/Cargo.lock b/Cargo.lock
--- a/Cargo.lock
+++ b/Cargo.lock
@@ -1,0 +1,1 @@
+name = \"some-generated-crate\"
diff --git a/old.rs b/old.rs
--- a/old.rs
+++ /dev/null
diff --git a/web/package-lock.json b/web/package-lock.json
+++ b/web/package-lock.json
+  \"resolved\": \"https://registry.example/x\",
";
        assert_eq!(
            parse_added_lines(diff),
            vec![
                "fn handwritten_helper() -> u32 {",
                "let value = handwritten_helper();"
            ]
        );
    }

    #[test]
    fn hook_is_installed_once_and_never_over_a_foreign_one() {
        let dir = std::env::temp_dir().join(format!("hindsight-git-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".git").join("hooks")).unwrap();
        assert_eq!(hook_state(&dir), HookState::Missing);
        let exe = Path::new("C:\\Program Files\\it's\\hindsight-daemon.exe");
        assert_eq!(install_hook(&dir, exe).unwrap(), HookState::Installed);
        let script = std::fs::read_to_string(dir.join(".git/hooks/post-commit")).unwrap();
        assert!(script.contains("C:/Program Files/it'\\''s/hindsight-daemon.exe"));
        assert_eq!(install_hook(&dir, exe).unwrap(), HookState::Installed);

        std::fs::write(dir.join(".git/hooks/post-commit"), "#!/bin/sh\necho mine\n").unwrap();
        assert_eq!(install_hook(&dir, exe).unwrap(), HookState::Foreign);
        assert_eq!(
            std::fs::read_to_string(dir.join(".git/hooks/post-commit")).unwrap(),
            "#!/bin/sh\necho mine\n"
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_rebase_in_progress_is_noticed() {
        let dir = std::env::temp_dir().join(format!("hindsight-rebase-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        assert!(git(&dir).arg("init").output().unwrap().status.success());
        assert!(!rebasing(&dir));
        for state in ["rebase-merge", "rebase-apply"] {
            std::fs::create_dir_all(dir.join(".git").join(state)).unwrap();
            assert!(rebasing(&dir), "{state}");
            std::fs::remove_dir_all(dir.join(".git").join(state)).unwrap();
        }
        assert!(!rebasing(&dir));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn repo_root_walks_up() {
        let dir = std::env::temp_dir().join(format!("hindsight-root-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        assert_eq!(repo_root(&dir.join("a/b")), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }
}
