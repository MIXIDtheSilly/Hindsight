//! Git: repo roots, paths inside a project, the `post-commit` hook that records commits,
//! and where you were in the repo when you took a snapshot.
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

/// The nearest ancestor of `dir` that holds `.git` (a directory, or a file in worktrees):
/// the checkout `dir` is in. Git commands run here, because `HEAD`, the index and the
/// branch belong to this checkout and not to the main repository's.
pub fn repo_root(dir: &Path) -> Option<PathBuf> {
    dir.ancestors()
        .take(40)
        .find(|p| p.join(".git").exists())
        .map(Path::to_path_buf)
}

/// The folder a working directory's files are named relative to (see [`project_path`]):
/// its checkout's root, else the directory itself. In a linked worktree that is the
/// worktree, not the main repository: its files are the ones you edit.
pub fn project_root(dir: &Path) -> PathBuf {
    repo_root(dir).unwrap_or_else(|| dir.to_path_buf())
}

/// The repository a checkout belongs to, which is what names the project.
///
/// A linked worktree (`git worktree add`, which Claude Code, Codex and Cursor use, often
/// with a random folder name) is the same project as the repository it was made from, so its
/// time is counted there and not as a project of its own.
#[derive(Debug, PartialEq, Eq)]
pub struct MainRepo {
    /// The main working tree, or for a bare repository the repository's own folder.
    pub path: PathBuf,
    /// The project's name: the folder's, without `.git` for a bare repository.
    pub name: Option<String>,
    /// There's no working tree at `path`, so git commands can't run there.
    pub bare: bool,
}

/// The name of a folder, as a project name.
fn folder_name(dir: &Path) -> Option<String> {
    dir.file_name().map(|n| n.to_string_lossy().into_owned())
}

/// `p` with its `.` and `..` components folded away, without touching the disk (unlike
/// `canonicalize`, which on Windows turns `C:\x` into `\\?\C:\x`).
fn tidy(p: &Path) -> PathBuf {
    use std::path::Component;
    let mut out = PathBuf::new();
    for c in p.components() {
        match c {
            Component::CurDir => {}
            Component::ParentDir => match out.components().next_back() {
                Some(Component::Normal(_)) => {
                    out.pop();
                }
                Some(Component::RootDir | Component::Prefix(_)) => {}
                _ => out.push(".."),
            },
            c => out.push(c),
        }
    }
    out
}

/// Where the `.git` *file* of a worktree or submodule points (its `gitdir:` line), or `None`
/// when `.git` is a directory, is missing, or isn't a pointer.
fn gitdir_target(checkout: &Path) -> Option<PathBuf> {
    let dot_git = checkout.join(".git");
    // A pointer is one short line; don't read a huge file someone named `.git`.
    if !std::fs::metadata(&dot_git).is_ok_and(|m| m.is_file() && m.len() <= 4096) {
        return None;
    }
    let text = std::fs::read_to_string(&dot_git).ok()?;
    let target = text.lines().find_map(|l| l.strip_prefix("gitdir:"))?.trim();
    // Relative to the checkout (newer git can write it that way); absolute replaces it.
    (!target.is_empty()).then(|| tidy(&checkout.join(target)))
}

/// The repository's own git folder, when `checkout` is a *linked worktree*: its `.git` file
/// points at `<common>/worktrees/<name>`, whose `commondir` file says where `<common>` is.
/// A submodule's `.git` file also points elsewhere (into the superproject's
/// `.git/modules`), but that folder has no `commondir`: a submodule is a repository of its
/// own, so this is `None` for it. `None` too when either file is gone or unreadable
/// (a worktree whose repository was moved or deleted).
///
/// Two small file reads, because hooks ask this on every event; no `git` is run.
fn linked_common_dir(checkout: &Path) -> Option<PathBuf> {
    let gitdir = gitdir_target(checkout)?;
    let common = std::fs::read_to_string(gitdir.join("commondir")).ok()?;
    let common = tidy(&gitdir.join(common.trim()));
    common.is_dir().then_some(common)
}

/// The folder holding the git data of `checkout` that worktrees share, and so its `hooks/`:
/// `.git` itself, or for a linked worktree the main repository's.
fn common_git_dir(checkout: &Path) -> Option<PathBuf> {
    let dot_git = checkout.join(".git");
    if dot_git.is_dir() {
        Some(dot_git)
    } else {
        linked_common_dir(checkout)
    }
}

/// The repository `checkout` (from [`repo_root`]) belongs to: itself, unless it's a linked
/// worktree, which resolves to the repository it was made from.
pub fn main_repo(checkout: &Path) -> MainRepo {
    let Some(common) = linked_common_dir(checkout) else {
        return MainRepo {
            path: checkout.to_path_buf(),
            name: folder_name(checkout),
            bare: false,
        };
    };
    // `<main>/.git`: the main working tree is its parent.
    if common
        .file_name()
        .is_some_and(|n| n.eq_ignore_ascii_case(".git"))
    {
        if let Some(main) = common.parent() {
            return MainRepo {
                path: main.to_path_buf(),
                name: folder_name(main),
                bare: false,
            };
        }
    }
    // Anything else is a bare repository, usually `<name>.git`.
    let name = folder_name(&common).map(|n| match n.strip_suffix(".git") {
        Some(stem) if !stem.is_empty() => stem.to_string(),
        _ => n,
    });
    MainRepo {
        path: common,
        name,
        bare: true,
    }
}

/// The project name for a working directory: its repository's folder (a linked worktree's
/// is its main repository's), else the directory's own name.
pub fn project_name(dir: &Path) -> Option<String> {
    match repo_root(dir) {
        Some(checkout) => main_repo(&checkout).name,
        None => folder_name(dir),
    }
}

/// The path to remember for a project, for the `repos` table: where its repository is, for
/// the commands that run later with no working directory (a snapshot's branch and changed
/// files, and checking that the agent's lines were kept).
///
/// This is the main repository, not the worktree `checkout` that was just seen, though git
/// commands about *this* commit or *this* file always run in the checkout. Worktrees are
/// made and deleted by agents all the time under random names, so a remembered one would
/// soon be gone, and the project would flip to a different one with each worktree seen.
/// The main repository stays, and is the one place every worktree's merged code ends up.
/// A bare repository has no files to look at, so for one the checkout is the best there is.
pub fn recorded_root(checkout: &Path) -> PathBuf {
    let main = main_repo(checkout);
    if main.bare {
        checkout.to_path_buf()
    } else {
        main.path
    }
}

/// `file` as events name it ([`hindsight_core::EventMeta::file_path`]): relative to the
/// project at `root`, with `/` between folders. A relative `file` is taken from `cwd`.
/// `None` for a file outside the project, a folder, or a path that climbs out with `..`:
/// nothing about the rest of your computer is ever sent. `None` too when the "project" is
/// your home folder or holds it, or is a whole drive (an agent started in `~` with no repo):
/// everything you have would be inside it.
pub fn project_path(root: &Path, cwd: &Path, file: &str) -> Option<String> {
    let home = directories::BaseDirs::new().map(|d| d.home_dir().to_path_buf());
    project_path_under(root, cwd, file, home.as_deref())
}

fn project_path_under(root: &Path, cwd: &Path, file: &str, home: Option<&Path>) -> Option<String> {
    use std::path::Component;
    let tidy_root = tidy(root);
    if tidy_root.parent().is_none() || home.is_some_and(|h| tidy(h).starts_with(&tidy_root)) {
        return None;
    }
    let full = cwd.join(file);
    if full.is_dir() {
        return None;
    }
    // Windows paths ignore case, and hooks spell the drive either way (`c:\` or `C:\`).
    let same = |a: Component, b: Component| {
        if cfg!(windows) {
            a.as_os_str()
                .to_string_lossy()
                .eq_ignore_ascii_case(&b.as_os_str().to_string_lossy())
        } else {
            a == b
        }
    };
    let mut rest = full.components().filter(|c| *c != Component::CurDir);
    for r in root.components().filter(|c| *c != Component::CurDir) {
        if !same(r, rest.next()?) {
            return None;
        }
    }
    let parts = rest
        .map(|c| match c {
            Component::Normal(s) => s.to_str().map(str::to_string),
            _ => None,
        })
        .collect::<Option<Vec<String>>>()?;
    let path = parts.join("/");
    hindsight_core::event::is_project_path(&path).then_some(path)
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
    } else if is_set("GEMINI_CLI") {
        // Gemini CLI puts `GEMINI_CLI=1` in the environment of its shell tool, not of its
        // hooks. Antigravity is checked first: its shell descends from Gemini CLI's.
        Some(Source::gemini_cli())
    } else if is_set("COPILOT_AGENT_SESSION_ID") {
        // Not `COPILOT_CLI`, `COPILOT_HOME` and the like, which Copilot's hooks and its
        // runtime carry too: only the agent's own commands get a session id.
        Some(Source::copilot())
    } else {
        None
    }
}

/// The commit just made in `root`, as an event. `root` is the checkout the commit was made
/// in (a linked worktree has its own `HEAD`), and the event is for the project that checkout
/// belongs to. `agent` is the agent that made it (see [`agent_from_env`]); its commits don't
/// count as a sign you were there.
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
        .with_project(project_name(root))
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
    /// Hooks live elsewhere (`core.hooksPath`), or there's no repository folder to put one
    /// in (a submodule's `.git` is a file, and a worktree whose repository is gone).
    Unavailable,
}

/// Where `root`'s `post-commit` hook goes. Every worktree of a repository shares the one
/// `hooks/` folder of its main repository, so that is where a worktree's hook lives, not
/// beside its `.git` file.
fn hook_path(root: &Path) -> Option<PathBuf> {
    Some(common_git_dir(root)?.join("hooks").join("post-commit"))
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
        // Gemini CLI's shell tool; Antigravity's own variables win over it.
        assert_eq!(
            agent_from_env(with(&["GEMINI_CLI"])),
            Some(Source::gemini_cli())
        );
        assert_eq!(
            agent_from_env(with(&["GEMINI_CLI", "ANTIGRAVITY_CONVERSATION_ID"])),
            Some(Source::antigravity_agent())
        );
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
    fn paths_are_named_inside_their_project() {
        let dir = std::env::temp_dir().join(format!("hindsight-paths-{}", uuid::Uuid::now_v7()));
        let root = dir.join("proj");
        std::fs::create_dir_all(root.join(".git")).unwrap();
        std::fs::create_dir_all(root.join("src")).unwrap();
        let file = root.join("src").join("lib.rs");
        let full = file.to_str().unwrap();
        assert_eq!(project_root(&root.join("src")), root);
        assert_eq!(
            project_path(&root, &root, full).as_deref(),
            Some("src/lib.rs")
        );
        // Relative to the working directory, which may be a folder inside the project.
        assert_eq!(
            project_path(&root, &root.join("src"), "lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            project_path(&root, &root, "./src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        // Outside the project, climbing out of it, or a folder: never named.
        let outside = dir.join("secret.txt");
        assert_eq!(project_path(&root, &root, outside.to_str().unwrap()), None);
        assert_eq!(project_path(&root, &root, "../secret.txt"), None);
        assert_eq!(project_path(&root, &root, "src/../../secret.txt"), None);
        assert_eq!(project_path(&root, &root, "src"), None);
        assert_eq!(
            project_path(&root, &root, full.trim_end_matches("lib.rs")),
            None
        );
        // A "project" that is your home folder, holds it, or is the whole drive names nothing.
        let home = dir.join("home").join("me");
        let key = home.join(".ssh").join("id_ed25519");
        let key = key.to_str().unwrap();
        for wide in [home.as_path(), &dir.join("home"), Path::new("/")] {
            assert_eq!(project_path_under(wide, wide, key, Some(&home)), None);
        }
        assert_eq!(
            project_path_under(
                &home.join("proj"),
                &home.join("proj"),
                "src/a.rs",
                Some(&home)
            )
            .as_deref(),
            Some("src/a.rs")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[cfg(windows)]
    #[test]
    fn windows_paths_match_whatever_the_case_of_the_drive() {
        let root = Path::new(r"C:\code\proj");
        assert_eq!(
            project_path(root, root, r"c:\code\proj\src\lib.rs").as_deref(),
            Some("src/lib.rs")
        );
        assert_eq!(
            project_path(root, root, "C:/code/proj/src/lib.rs").as_deref(),
            Some("src/lib.rs")
        );
    }

    #[test]
    fn repo_root_walks_up() {
        let dir = std::env::temp_dir().join(format!("hindsight-root-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(dir.join(".git")).unwrap();
        std::fs::create_dir_all(dir.join("a/b")).unwrap();
        assert_eq!(repo_root(&dir.join("a/b")), Some(dir.clone()));
        let _ = std::fs::remove_dir_all(&dir);
    }

    // ---- worktrees ------------------------------------------------------------------------

    fn temp_dir(tag: &str) -> PathBuf {
        let dir = std::env::temp_dir().join(format!("hindsight-{tag}-{}", uuid::Uuid::now_v7()));
        std::fs::create_dir_all(&dir).unwrap();
        dir
    }

    /// How git spells a path inside the files it writes.
    fn spelled(p: &Path) -> String {
        p.to_string_lossy().replace('\\', "/")
    }

    /// Make `wt` a linked worktree of the repository whose git folder is `common`, laid out
    /// the way `git worktree add` does it.
    fn link_worktree(common: &Path, wt: &Path, name: &str) {
        let admin = common.join("worktrees").join(name);
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../..\n").unwrap();
        std::fs::write(
            admin.join("gitdir"),
            format!("{}\n", spelled(&wt.join(".git"))),
        )
        .unwrap();
        std::fs::create_dir_all(wt).unwrap();
        std::fs::write(wt.join(".git"), format!("gitdir: {}\n", spelled(&admin))).unwrap();
    }

    #[test]
    fn a_worktree_is_its_main_repo_whatever_it_is_called() {
        let dir = temp_dir("wt");
        let main = dir.join("hindsight-main");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        let wt = dir.join("zealous-otter-1f3a");
        link_worktree(&main.join(".git"), &wt, "zealous-otter-1f3a");
        std::fs::create_dir_all(wt.join("src/deep")).unwrap();

        for cwd in [&wt, &wt.join("src/deep"), &main] {
            assert_eq!(project_name(cwd).as_deref(), Some("hindsight-main"));
        }
        // Git commands and file paths still belong to the worktree's own checkout.
        assert_eq!(repo_root(&wt.join("src/deep")), Some(wt.clone()));
        assert_eq!(project_root(&wt.join("src")), wt);
        // What's remembered for the project is the main repo, from either.
        assert_eq!(recorded_root(&wt), main);
        assert_eq!(recorded_root(&main), main);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_inside_the_main_repo_is_its_main_repo() {
        // Claude Code puts its worktrees in `<repo>/.claude/worktrees/<name>`.
        let dir = temp_dir("nested");
        let main = dir.join("proj");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        let wt = main.join(".claude/worktrees/bold-fox");
        link_worktree(&main.join(".git"), &wt, "bold-fox");

        assert_eq!(project_name(&wt).as_deref(), Some("proj"));
        assert_eq!(repo_root(&wt), Some(wt.clone()));
        assert_eq!(recorded_root(&wt), main);
        // Before the agent has stepped into it, the folder is just inside the main repo.
        assert_eq!(
            project_name(&main.join(".claude/worktrees")).as_deref(),
            Some("proj")
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn worktrees_of_a_bare_repo_are_named_after_it() {
        let dir = temp_dir("bare");
        let bare = dir.join("proj.git");
        std::fs::create_dir_all(bare.join("objects")).unwrap();
        let wt = dir.join("feature-x");
        link_worktree(&bare, &wt, "feature-x");

        assert_eq!(project_name(&wt).as_deref(), Some("proj"));
        let main = main_repo(&wt);
        assert!(main.bare);
        assert_eq!(main.path, bare);
        // No files to look at in the bare repo: the checkout is what can be read.
        assert_eq!(recorded_root(&wt), wt);

        // A bare repo folder needn't end in `.git`, and one that does isn't left nameless.
        let plain = dir.join("shared");
        std::fs::create_dir_all(&plain).unwrap();
        let wt2 = dir.join("other");
        link_worktree(&plain, &wt2, "other");
        assert_eq!(project_name(&wt2).as_deref(), Some("shared"));
        let dotgit = dir.join(".git");
        std::fs::create_dir_all(&dotgit).unwrap();
        let wt3 = dir.join("third");
        link_worktree(&dotgit, &wt3, "third");
        assert_eq!(
            project_name(&wt3).as_deref(),
            Some(dir.file_name().unwrap().to_str().unwrap())
        );
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_submodule_keeps_its_own_name() {
        // `.git` is a file here too, but it points into the superproject's `.git/modules`,
        // which has no `commondir`: the submodule is a repository of its own.
        let dir = temp_dir("sub");
        let sup = dir.join("super");
        std::fs::create_dir_all(sup.join(".git/modules/engine")).unwrap();
        let sub = sup.join("libs/engine");
        std::fs::create_dir_all(sub.join("src")).unwrap();
        std::fs::write(sub.join(".git"), "gitdir: ../../.git/modules/engine\n").unwrap();

        assert_eq!(project_name(&sub.join("src")).as_deref(), Some("engine"));
        assert_eq!(project_name(&sup).as_deref(), Some("super"));
        assert_eq!(repo_root(&sub.join("src")), Some(sub.clone()));
        assert_eq!(recorded_root(&sub), sub);
        // Its hooks aren't ours to place.
        assert_eq!(hook_state(&sub), HookState::Unavailable);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_that_cant_be_followed_is_named_for_its_own_folder() {
        let dir = temp_dir("dangling");
        let broken = |text: &str| {
            let wt = dir.join(format!("wt-{}", uuid::Uuid::now_v7()));
            std::fs::create_dir_all(&wt).unwrap();
            std::fs::write(wt.join(".git"), text).unwrap();
            wt
        };
        let gone = spelled(&dir.join("deleted/.git/worktrees/x"));
        // The repository was deleted, so the pointer leads nowhere.
        let wt = broken(&format!("gitdir: {gone}\n"));
        assert_eq!(
            project_name(&wt),
            wt.file_name().map(|n| n.to_string_lossy().into_owned())
        );
        assert_eq!(recorded_root(&wt), wt);
        assert_eq!(hook_state(&wt), HookState::Unavailable);
        assert!(install_hook(&wt, Path::new("hindsight-daemon")).is_ok());
        assert!(!dir.join("deleted").exists());
        // The pointer works but `commondir` leads nowhere.
        let admin = dir.join("moved/.git/worktrees/y");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), "../../../nowhere\n").unwrap();
        let wt = broken(&format!("gitdir: {}\n", spelled(&admin)));
        assert_eq!(
            project_name(&wt),
            wt.file_name().map(|n| n.to_string_lossy().into_owned())
        );
        // Not a pointer at all: empty, a stray line, a directory name that isn't there.
        for text in [
            "",
            "\n",
            "hello\n",
            "gitdir:\n",
            "gitdir: \n",
            "gitdir: ../../..\n",
        ] {
            let wt = broken(text);
            assert_eq!(
                project_name(&wt),
                wt.file_name().map(|n| n.to_string_lossy().into_owned()),
                "{text:?}"
            );
        }
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktree_with_relative_pointers_is_followed() {
        // Newer git can write `gitdir:` relative to the worktree, and `commondir` absolute.
        let dir = temp_dir("relative");
        let main = dir.join("proj");
        std::fs::create_dir_all(main.join(".git")).unwrap();
        let admin = main.join(".git/worktrees/w");
        std::fs::create_dir_all(&admin).unwrap();
        std::fs::write(admin.join("commondir"), spelled(&main.join(".git"))).unwrap();
        let wt = dir.join("w");
        std::fs::create_dir_all(&wt).unwrap();
        std::fs::write(wt.join(".git"), "gitdir: ../proj/.git/worktrees/w\n").unwrap();
        assert_eq!(project_name(&wt).as_deref(), Some("proj"));
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn a_worktrees_commits_are_recorded_for_the_main_repo() {
        let dir = temp_dir("wt-commit");
        let main = dir.join("main-repo");
        std::fs::create_dir_all(&main).unwrap();
        let ok = |root: &Path, args: &[&str]| {
            let out = git(root)
                .args(["-c", "user.name=t", "-c", "user.email=t@example.com"])
                .args(["-c", "commit.gpgsign=false"])
                .args(args)
                .output()
                .unwrap();
            assert!(out.status.success(), "git {args:?}: {out:?}");
        };
        ok(&main, &["init"]);
        ok(&main, &["commit", "--allow-empty", "-m", "first"]);
        let wt = dir.join("agent-wt-7c1e");
        ok(
            &main,
            &["worktree", "add", "-b", "feature-x", wt.to_str().unwrap()],
        );

        // The real layout resolves like the made-up ones.
        let checkout = repo_root(&wt).unwrap();
        assert_eq!(project_name(&checkout).as_deref(), Some("main-repo"));
        assert_eq!(recorded_root(&checkout), main);

        // A hook script that notes it ran, in place of the daemon.
        let marker = dir.join("ran.txt");
        let fake = dir.join("fake-daemon.sh");
        std::fs::write(
            &fake,
            format!("#!/bin/sh\necho \"$*\" > '{}'\n", spelled(&marker)),
        )
        .unwrap();
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&fake, std::fs::Permissions::from_mode(0o755)).unwrap();
        }
        assert_eq!(hook_state(&checkout), HookState::Missing);
        assert_eq!(
            install_hook(&checkout, &fake).unwrap(),
            HookState::Installed
        );
        // Installed once, in the repository's own `hooks/`, and seen from every checkout.
        assert!(main.join(".git/hooks/post-commit").is_file());
        assert!(wt.join(".git").is_file());
        assert_eq!(hook_state(&main), HookState::Installed);
        assert_eq!(hook_state(&checkout), HookState::Installed);

        // A commit in the worktree runs it, and records the worktree's HEAD (its own
        // branch) for the main repo's project.
        ok(
            &checkout,
            &["commit", "--allow-empty", "-m", "from the worktree"],
        );
        assert_eq!(std::fs::read_to_string(&marker).unwrap().trim(), "git-hook");
        let event = commit_event(&checkout, Utc::now(), None);
        assert_eq!(event.project.as_deref(), Some("main-repo"));
        assert_eq!(event.meta.git_branch.as_deref(), Some("feature-x"));
        assert_ne!(head(&main).0, event.meta.git_branch);
        assert_ne!(head(&main).1, event.meta.commit_hash);
        let _ = std::fs::remove_dir_all(&dir);
    }
}
