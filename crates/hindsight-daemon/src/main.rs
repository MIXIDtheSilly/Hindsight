//! Hindsight daemon: local collector + CLI.
//!
//! * `run`    – start the local API (127.0.0.1 only) and the background sync loop
//! * `emit`   – read an agent hook payload on stdin and record it (silent, always exit 0)
//! * `sync`   – upload new event batches to the server right now
//! * `status` – show what the daemon has collected
//! * `login`  – link this device to your Hindsight account (device-code flow)
//! * `git-hook` – record the commit just made (run by the `post-commit` hook)
//! * `install-git-hook` – add that hook to a repo
//! * `connect` / `disconnect` – hook this daemon into Claude Code, OpenCode, VS Code and Zed,
//!   or take it out again (run by the installer and the desktop app)
//! * `lsp`    – a language server Zed runs to count your typing (see `lsp.rs`)
//!
//! While running it also reads the threads of Zed's own agent (see `zed_agent.rs`), which
//! has no hooks to call `emit`.
//!
//! Designed for old laptops: single-threaded runtime, a small SQLite cache, no screen
//! capture, and no work at all between events.

mod account;
mod antigravity;
mod api;
mod byte;
mod codex;
mod config;
mod connect;
mod copilot;
mod cursor;
mod db;
mod editor;
mod gemini;
mod git;
mod history;
mod hook;
mod login;
mod lsp;
mod pictures;
mod presence;
mod profile;
mod recap;
mod review;
mod sync;
mod typing;
mod wakatime;
mod watchdog;
mod zed_agent;

use std::io::Read;
use std::net::{Ipv4Addr, SocketAddr, TcpStream};
use std::sync::Arc;
use std::time::{Duration, Instant};

use anyhow::{Context, Result};
use chrono::Utc;
use clap::{Parser, Subcommand};
use hindsight_core::{EventKind, Source};

use crate::config::Config;
use crate::db::Db;

#[derive(Parser)]
#[command(
    name = "hindsight-daemon",
    version,
    about = "Hindsight local collector"
)]
struct Cli {
    #[command(subcommand)]
    command: Command,
}

#[derive(Subcommand)]
enum Command {
    /// Start the local API and background sync.
    Run,
    /// Record an agent hook event read from stdin (prints nothing but the answer Cursor or
    /// Antigravity waits for, always exits 0).
    Emit {
        /// Which tool produced the payload.
        #[arg(long, default_value = "claude-code")]
        source: String,
    },
    /// Seal pending events and upload the batches the server doesn't have yet.
    Sync,
    /// Show collected data, chain head and sync state.
    Status {
        /// Re-verify the entire hash chain from disk.
        #[arg(long)]
        verify: bool,
    },
    /// Link this device to your account.
    Login {
        /// Server base URL (default: HINDSIGHT_SERVER_URL).
        #[arg(long)]
        server: Option<String>,
        /// Only print the link; do not try to open a browser (e.g. over SSH).
        #[arg(long)]
        no_browser: bool,
    },
    /// Record the commit just made in the current repo (run by the post-commit hook).
    #[command(hide = true)]
    GitHook,
    /// Add the post-commit hook to a repo (default: the current directory's).
    InstallGitHook {
        /// A directory inside the repo.
        path: Option<std::path::PathBuf>,
    },
    /// Print what presence sees every second (focused app, idle time) without recording
    /// anything, to check it works on this desktop. Ctrl+C stops it.
    Presence,
    /// Print what would be recorded from Zed's own agent as you use it, without recording
    /// anything, to check it works. Ctrl+C stops it.
    ZedAgent,
    /// Hook this daemon into the tools you have installed: Claude Code's hooks, the OpenCode
    /// plugin, and the VS Code / Cursor extension. Safe to run again; changes only what's
    /// missing or points at another copy of the daemon.
    Connect {
        /// The extension package (`.vsix`) to install into VS Code and Cursor.
        #[arg(long)]
        vscode_extension: Option<std::path::PathBuf>,
    },
    /// Serve the Language Server Protocol on stdin/stdout, counting your typing. Zed's
    /// Hindsight extension runs this; it offers no language features.
    Lsp,
    /// Remove what `connect` added. Commit hooks in your repos stay; they do nothing once
    /// the daemon is gone.
    Disconnect,
}

fn main() {
    let cli = Cli::parse();
    // `emit` runs inside agent hooks: anything on stdout would be injected into the
    // agent's context, and a non-zero exit would surface as a hook error. So it must
    // never print (except the empty answers Cursor and Antigravity wait for), never panic
    // loudly and always exit 0.
    if let Command::Emit { source } = &cli.command {
        std::panic::set_hook(Box::new(|_| std::process::exit(0)));
        if let Err(e) = emit(source) {
            log_emit_error(&e);
        }
        return;
    }
    // The git hook must never block or fail a commit either.
    if let Command::GitHook = &cli.command {
        std::panic::set_hook(Box::new(|_| std::process::exit(0)));
        if let Err(e) = git_hook() {
            log_emit_error(&e);
        }
        return;
    }

    if let Err(e) = real_main(cli) {
        eprintln!("error: {e:#}");
        std::process::exit(1);
    }
}

fn real_main(cli: Cli) -> Result<()> {
    let cfg = Config::load()?;
    match cli.command {
        Command::Run => runtime()?.block_on(run(cfg)),
        Command::Login { server, no_browser } => {
            runtime()?.block_on(login::login(&cfg, server, !no_browser))
        }
        Command::Sync => runtime()?.block_on(async {
            let db = Db::open(&cfg.db_path())?;
            match sync::sync_once(&db, &cfg, &sync::client()?).await? {
                Some(r) => println!(
                    "uploaded {} batches ({} events); the server now holds batch #{}",
                    r.uploaded_batches, r.uploaded_events, r.server_seq
                ),
                None => println!("not logged in: run `hindsight-daemon login` first"),
            }
            Ok(())
        }),
        Command::Status { verify } => status(&cfg, verify),
        Command::Presence => {
            tracing_subscriber::fmt()
                .with_env_filter(
                    tracing_subscriber::EnvFilter::try_from_default_env()
                        .unwrap_or_else(|_| "hindsight_daemon=info".into()),
                )
                .with_writer(std::io::stderr)
                .init();
            runtime()?.block_on(presence::check())
        }
        Command::ZedAgent => runtime()?.block_on(zed_agent::check()),
        Command::InstallGitHook { path } => {
            let dir = match path {
                Some(p) => p,
                None => std::env::current_dir()?,
            };
            let root = git::repo_root(&dir).context("not inside a git repository")?;
            let exe = std::env::current_exe()?;
            match git::install_hook(&root, &exe)? {
                git::HookState::Installed => println!("post-commit hook installed in {}", root.display()),
                git::HookState::Foreign => println!(
                    "{} already has its own post-commit hook; add this line to it:\n  \"{}\" git-hook",
                    root.display(),
                    exe.display()
                ),
                git::HookState::Unavailable | git::HookState::Missing => println!(
                    "{} keeps hooks elsewhere (core.hooksPath); add `hindsight-daemon git-hook` to its post-commit hook",
                    root.display()
                ),
            }
            if let Some(project) = git::project_name(&root) {
                // The main repo's path, even from a worktree (see `git::recorded_root`).
                let recorded = git::recorded_root(&root);
                Db::open(&cfg.db_path())?.upsert_repo(&project, &recorded.to_string_lossy())?;
            }
            Ok(())
        }
        Command::Connect { vscode_extension } => {
            let exe = std::env::current_exe().context("finding this binary")?;
            if !connect::connect(&exe, vscode_extension.as_deref())? {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Lsp => lsp::run(cfg),
        Command::Disconnect => {
            if !connect::disconnect()? {
                std::process::exit(1);
            }
            Ok(())
        }
        Command::Emit { .. } | Command::GitHook => Ok(()),
    }
}

fn runtime() -> Result<tokio::runtime::Runtime> {
    Ok(tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()?)
}

// ---- emit ---------------------------------------------------------------------------

/// Agent runs started by the daemon itself (day summaries) set this, so their hooks
/// record nothing and writing a summary never counts as you working.
const SKIP_EMIT_ENV: &str = "HINDSIGHT_SKIP_EMIT";

fn emit(source: &str) -> Result<()> {
    if std::env::var_os(SKIP_EMIT_ENV).is_some() {
        return Ok(());
    }
    let cfg = Config::load()?;
    // Hook payloads can be large (tool output); cap what we are willing to read.
    let mut bytes = Vec::new();
    std::io::stdin()
        .take(8 * 1024 * 1024)
        .read_to_end(&mut bytes)?;
    let raw = hook::decode_stdin(&bytes);
    let source = Source::parse(source);
    if run_by_another_agent(&source, |name| std::env::var_os(name).is_some()) {
        return Ok(());
    }
    // Cursor's hooks have their own names and fields (see `cursor`), and Cursor reads what
    // the hook prints, so that goes out first, whatever happens after.
    let cursor_payload = if source == Source::cursor_agent() {
        let v: serde_json::Value = serde_json::from_str(&raw).context("parsing hook JSON")?;
        print!("{}", cursor::response(&v));
        let _ = std::io::Write::flush(&mut std::io::stdout());
        Some(v)
    } else {
        None
    };
    // Antigravity's too (see `antigravity`), and it waits for each hook's answer, so hooks
    // that record nothing end before the database is opened.
    let antigravity_payload = if source == Source::antigravity_agent() {
        let v: serde_json::Value = serde_json::from_str(&raw).context("parsing hook JSON")?;
        print!("{}", antigravity::RESPONSE);
        let _ = std::io::Write::flush(&mut std::io::stdout());
        if !antigravity::wanted(&v) {
            return Ok(());
        }
        Some(v)
    } else {
        None
    };
    // Gemini CLI's too (see `gemini`), but it reads nothing we print: hooks for events we
    // don't record end before the database is opened.
    let gemini_payload = if source == Source::gemini_cli() {
        let v: serde_json::Value = serde_json::from_str(&raw).context("parsing hook JSON")?;
        if !gemini::wanted(&v) {
            return Ok(());
        }
        Some(v)
    } else {
        None
    };
    // Copilot's tools and events are renamed to Claude Code's (see `copilot`). It reads a
    // hook's stdout only to act on a JSON answer, and an empty one is the safe answer.
    let copilot_payload = if source == Source::copilot() {
        Some(serde_json::from_str::<serde_json::Value>(&raw).context("parsing hook JSON")?)
    } else {
        None
    };
    let mut input: hook::HookInput = match (&cursor_payload, &antigravity_payload, &gemini_payload)
    {
        (Some(v), _, _) => cursor::translate(v),
        (_, Some(v), _) => antigravity::translate(v),
        (_, _, Some(v)) => gemini::translate(v),
        _ => match &copilot_payload {
            Some(v) => copilot::translate(v),
            None => serde_json::from_str(&raw).context("parsing hook JSON")?,
        },
    };
    // Hooks inherit Claude Code's environment, which says whether the session is headless.
    if source == Source::ClaudeCode {
        let var = |name| std::env::var(name).ok();
        input.headless = hook::is_headless(
            var("CLAUDE_CODE_SESSION_ATTENDED").as_deref(),
            var("CLAUDE_CODE_ENTRYPOINT").as_deref(),
        );
    }
    // Codex's transcript, or its lack of one, says whether a program sent the prompt; only a
    // prompt needs it.
    if source == Source::codex() && input.hook_event_name.as_deref() == Some("UserPromptSubmit") {
        input.headless = codex::prompt_is_headless(input.transcript_path.as_deref());
    }

    let db = Db::open(&cfg.db_path())?;
    let hasher = db.hasher()?;
    let now = Utc::now();
    if let Some(v) = &cursor_payload {
        cursor::note_session(&db, &hasher, v, &mut input)?;
        // An accepted Tab completion: its lines are the AI's, kept locally, and no event.
        let lines = cursor::tab_line_hashes(v, &hasher);
        if let (false, Some(p)) = (lines.is_empty(), cursor::tab_project(v)) {
            db.insert_ai_lines(&p, &lines, now)?;
        }
    }
    // Gemini CLI's tool timings, headless verdict and tokens (in its chat file).
    if let Some(v) = &gemini_payload {
        gemini::annotate(&db, &hasher, v, &mut input, now)?;
    }
    // Copilot's hooks carry no model, tokens or tool duration: they're read from the session's
    // log (see `copilot`), when there is one.
    if let Some(v) = &copilot_payload {
        match input.hook_event_name.as_deref() {
            Some("Stop") => input.agent_usage = copilot::run_usage(&db, &hasher, &input),
            Some("PostToolUse" | "PostToolUseFailure") => {
                input.duration_ms = copilot::tool_duration(v);
            }
            _ => {}
        }
    }
    // Stopping Copilot's agent runs no hook: its log says when, and the next prompt finds out.
    let mut from_transcript = Vec::new();
    if copilot_payload.is_some() && input.hook_event_name.as_deref() == Some("UserPromptSubmit") {
        for run in copilot::stopped_runs(&db, &hasher, &input) {
            let mut fin = hindsight_core::Event::new(
                run.at.unwrap_or(now),
                source.clone(),
                EventKind::AgentRunFinished,
            )
            .with_project(input.cwd.as_deref().and_then(hook::project_from_cwd));
            fin.meta.session_hash = input.session_id.as_deref().map(|s| hasher.hash(s));
            fin.meta.interrupts = Some(1);
            attach_usage(&mut fin, &run.usage.tokens(), run.usage.model.clone());
            attach_reply(&mut fin, run.usage.reply_chars.unwrap_or(0));
            from_transcript.push(fin);
        }
    }
    // Antigravity's prompts and tokens are in its transcript.
    if let Some(v) = &antigravity_payload {
        let turn = antigravity::read_turn(&db, &hasher, v, now, false)?;
        from_transcript.extend(turn.events);
        input.agent_usage = turn.usage;
    }
    let mut events = hook::map_hook(&input, source.clone(), now, &hasher);
    events.splice(0..0, from_transcript);
    // The agent edited files: reading one in the editor now counts as reviewing it.
    if input.hook_event_name.as_deref() == Some("PostToolUse") {
        if let (Some(tool), Some(ti)) = (&input.tool_name, &input.tool_input) {
            for path in hook::edited_paths(tool, ti) {
                review::note_agent_edit(&db, &hasher, path, input.cwd.as_deref(), now)?;
            }
        }
    }
    let project = input.cwd.as_deref().and_then(hook::project_from_cwd);

    // A finished run: add the tokens it used. An agent with no transcript counts them itself
    // (OpenCode, and Cursor on `stop`), Codex reports each model request's (added up in
    // `codex`), and Claude Code's are read from the session transcript.
    let at_stop = events.iter().any(|e| e.kind == EventKind::AgentRunFinished);
    let at_prompt = input.hook_event_name.as_deref() == Some("UserPromptSubmit");
    let session_hash = events.first().and_then(|e| e.meta.session_hash.clone());
    match (&input.agent_usage, input.transcript_path.as_deref()) {
        _ if source == Source::codex() => {
            let session = input.session_id.as_deref().map(|s| hasher.hash(s));
            if input.hook_event_name.as_deref() == Some("PostModelRequest") {
                codex::add_request(&db, session.as_deref(), &input)?;
            } else if at_stop {
                let tokens = codex::take_run(&db, session.as_deref(), &input)?;
                if let Some(fin) = finished_run(&mut events) {
                    attach_usage(fin, &tokens, input.model.clone());
                    // Codex says only what its last message was, not the ones before it.
                    if let Some(chars) = input.last_message_chars {
                        attach_reply(fin, chars);
                    }
                }
            }
        }
        (Some(u), _) => {
            if let Some(fin) = finished_run(&mut events) {
                attach_usage(fin, &u.tokens(), u.model.clone());
                if let Some(chars) = u.reply_chars {
                    attach_reply(fin, chars);
                }
            }
        }
        // Claude Code fires no hook when you stop it, so the transcript is also read at
        // each prompt (your next move after Esc, usually) for the runs you stopped.
        (None, Some(path)) if at_stop || at_prompt => {
            let path = std::path::Path::new(path);
            let key = format!(
                "transcript_offset:{}",
                session_hash.as_deref().unwrap_or("none")
            );
            let stored = db.kv_get(&key)?.and_then(|v| v.parse::<u64>().ok());
            // First read of this session: count only usage since we started seeing it (its
            // first event; this hook itself if there is none). Earlier usage, or history a
            // resumed session carries over, belongs to no run recorded here.
            let since = match (stored, session_hash.as_deref()) {
                (None, Some(s)) => Some(
                    db.first_session_event(s, now - chrono::Duration::days(7))?
                        .unwrap_or(now),
                ),
                (None, None) => Some(now),
                (Some(_), _) => None,
            };
            let offset = stored.unwrap_or(0);
            let read = if at_stop {
                hook::transcript_usage(path, offset, since).map(Some)
            } else {
                hook::transcript_interrupts(path, offset, since)
            };
            if let Ok(Some(u)) = read {
                let ends = hook::run_ends(u, now, at_stop);
                if let Some(next) = ends.next_offset {
                    db.kv_set(&key, &next.to_string())?;
                }
                if let Some(fin) = finished_run(&mut events) {
                    attach_usage(fin, &ends.tokens, ends.model);
                    attach_reply(fin, ends.reply_chars);
                }
                // Each stopped run ends when you stopped it, before this hook's events.
                let stopped = ends.stopped.into_iter().map(|(at, tokens, model, chars)| {
                    let mut fin =
                        hindsight_core::Event::new(at, source.clone(), EventKind::AgentRunFinished)
                            .with_project(project.clone());
                    fin.meta.session_hash.clone_from(&session_hash);
                    fin.meta.interrupts = Some(1);
                    attach_usage(&mut fin, &tokens, model);
                    attach_reply(&mut fin, chars);
                    fin
                });
                events.splice(0..0, stopped);
            }
        }
        _ => {}
    }
    for event in &events {
        db.insert_event(event)?;
    }

    // Remember lines the agent wrote, to see later how many you kept (local only).
    if let Some(p) = &project {
        let lines = hook::ai_line_hashes(&input, &hasher);
        if !lines.is_empty() {
            db.insert_ai_lines(p, &lines, now)?;
        }
    }

    if let (Some(p), Some(cwd)) = (&project, input.cwd.as_deref()) {
        note_repo(&db, p, cwd)?;
    }
    Ok(())
}

/// Whether a Claude Code hook was run by Cursor, which also runs the hooks in
/// `~/.claude/settings.json` (its CLI does, seen in `cursor-agent` 2026.11.22). Cursor's
/// own hooks already record what its agent does, so this one records nothing. Cursor puts
/// `CURSOR_VERSION` in the environment of the hooks it runs, and only there: not in its
/// agent's shell or your terminals, so Claude Code started from Cursor still counts.
fn run_by_another_agent(source: &Source, is_set: impl Fn(&str) -> bool) -> bool {
    *source == Source::ClaudeCode && is_set("CURSOR_VERSION")
}

/// Learn where the agent's project's repo is, and add the commit hook once per repo.
pub(crate) fn note_repo(db: &Db, project: &str, cwd: &str) -> Result<()> {
    let Some(root) = git::repo_root(std::path::Path::new(cwd)) else {
        return Ok(());
    };
    // The repo's own path, whichever of its worktrees this is (see `git::recorded_root`); the
    // hook goes in the repo's shared `hooks/`, so it's checked once for all of them.
    let root_s = git::recorded_root(&root).to_string_lossy().into_owned();
    if db.repo_root(project)?.as_deref() != Some(root_s.as_str()) {
        db.upsert_repo(project, &root_s)?;
    }
    let checked = format!("git_hook_checked:{root_s}");
    if git::auto_install_enabled() && db.kv_get(&checked)?.is_none() {
        db.kv_set(&checked, "1")?;
        if let Ok(exe) = std::env::current_exe() {
            let _ = git::install_hook(&root, &exe);
        }
    }
    Ok(())
}

/// Put a finished run's token counts and model id on its event.
/// The run this hook finishes, if it finishes one.
fn finished_run(events: &mut [hindsight_core::Event]) -> Option<&mut hindsight_core::Event> {
    events
        .iter_mut()
        .find(|e| e.kind == EventKind::AgentRunFinished)
}

pub(crate) fn attach_usage(
    fin: &mut hindsight_core::Event,
    tokens: &hindsight_core::pricing::Tokens,
    model: Option<String>,
) {
    if tokens.total() == 0 {
        return;
    }
    fin.meta.model = model;
    fin.meta.input_tokens = Some(tokens.input);
    fin.meta.output_tokens = Some(tokens.output);
    fin.meta.cache_read_tokens = Some(tokens.cache_read);
    fin.meta.cache_write_tokens = Some(tokens.cache_write);
    if fin.check_text().is_err() {
        fin.meta.model = None; // an odd model id is not worth losing the run over
    }
}

/// How much text the agent showed during the run that `fin` ends, so reading it is credited
/// for as long as that takes (see `hindsight_core::attention::reading_time`).
pub(crate) fn attach_reply(fin: &mut hindsight_core::Event, chars: u64) {
    fin.meta.reply_len = Some(u32::try_from(chars).unwrap_or(u32::MAX));
}

/// Run by the `post-commit` hook from the repo's top directory.
fn git_hook() -> Result<()> {
    let cfg = Config::load()?;
    let cwd = std::env::current_dir()?;
    let root = git::repo_root(&cwd).unwrap_or(cwd);
    if git::rebasing(&root) {
        return Ok(()); // a replay of commits already recorded
    }
    // An agent's shell says so (CLAUDECODE, OPENCODE_SESSION_ID, CODEX_TOOL_CALL_ID): then
    // the agent made this commit, not you.
    let agent = git::agent_from_env(|name| std::env::var_os(name).is_some());
    let mut event = git::commit_event(&root, Utc::now(), agent);
    let db = Db::open(&cfg.db_path())?;
    if let Some(p) = &event.project {
        // `root` is the checkout the commit was made in, which every git command below runs
        // in; the path kept for the project is the main repo's.
        db.upsert_repo(p, &git::recorded_root(&root).to_string_lossy())?;
        // Who wrote the lines this commit adds: you, only if you typed them in an editor
        // with the Hindsight extension (it left a keyed hash of each line you typed).
        // Everything else (the agent's edits and shell commands, pastes, generated code)
        // isn't yours. Lines and hashes stay here; only the counts are kept.
        if let Some(lines) = git::added_lines(&root) {
            let hasher = db.hasher()?;
            let hashes: Vec<String> = lines.iter().map(|l| hook::line_hash(&hasher, l)).collect();
            let typed = db.claim_typed_lines(p, &hashes)?;
            let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
            event.meta.typed_lines = Some(count(typed));
            event.meta.agent_lines = Some(count(hashes.len() - typed));
        }
    }
    event.check_text().map_err(|e| anyhow::anyhow!(e))?;
    db.insert_event(&event)
}

fn log_emit_error(e: &anyhow::Error) {
    use std::io::Write;
    let Ok(cfg) = Config::load() else { return };
    let path = cfg.data_dir.join("emit.log");
    // Keep the log from growing without bound.
    if std::fs::metadata(&path).is_ok_and(|m| m.len() > 256 * 1024) {
        let _ = std::fs::remove_file(&path);
    }
    if let Ok(mut f) = std::fs::OpenOptions::new()
        .create(true)
        .append(true)
        .open(path)
    {
        let _ = writeln!(f, "{} emit error: {e:#}", Utc::now().to_rfc3339());
    }
}

// ---- status -----------------------------------------------------------------------------

fn status(cfg: &Config, verify: bool) -> Result<()> {
    let db = Db::open(&cfg.db_path())?;
    let st = api::build_status(&db, cfg, 0)?;
    let running = TcpStream::connect_timeout(
        &SocketAddr::from((Ipv4Addr::LOCALHOST, cfg.port)),
        Duration::from_millis(250),
    )
    .is_ok();

    println!("hindsight-daemon {}", st.version);
    println!(
        "  daemon:        {}",
        if running { "running" } else { "not running" }
    );
    println!("  data dir:      {}", cfg.data_dir.display());
    println!(
        "  events:        {} ({} not yet sealed)",
        st.event_count, st.pending_events
    );
    match &st.chain_head {
        Some(h) => println!("  chain head:    #{} {}", h.seq, &h.hash[..16]),
        None => println!("  chain head:    (empty)"),
    }
    println!(
        "  logged in:     {}",
        if st.logged_in {
            "yes"
        } else {
            "no (run `login`)"
        }
    );
    match st.last_sync_at {
        Some(t) => println!("  last sync:     {}", t.to_rfc3339()),
        None => println!("  last sync:     never"),
    }
    if let Some(s) = st.snoozed_until {
        println!("  snoozed until: {}", s.to_rfc3339());
    }
    let now = Utc::now();
    let official = match config::Device::load(cfg) {
        Some(device) => runtime()?
            .block_on(async { recap::official(&device, &sync::client()?, now).await })
            .ok(),
        None => None,
    };
    let r = match official {
        Some(r) => r,
        None => recap::estimate(&db, now)?,
    };
    if r.estimated {
        println!("  today:         (estimate: server not reachable, this computer only)");
    }
    println!(
        "  today:         {} effort ({} hands-on, {} watching), {} unattended, {} total, {} check-ins",
        hindsight_core::api::human_readable(r.effort_seconds() as f64),
        hindsight_core::api::human_readable(r.human_seconds as f64),
        hindsight_core::api::human_readable(r.ai_assisted_seconds as f64),
        hindsight_core::api::human_readable(r.unattended_seconds as f64),
        hindsight_core::api::human_readable(r.total_seconds() as f64),
        r.checkins
    );
    if verify {
        match db.verify_chain()? {
            Ok(n) => println!("  chain verify:  OK ({n} batches)"),
            Err(e) => println!("  chain verify:  FAILED: {e}"),
        }
    }
    Ok(())
}

// ---- run ----------------------------------------------------------------------------------

async fn run(cfg: Config) -> Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env()
                // axum's own warnings too: it reports a listener that can't accept (out of
                // open files, say) only through its log.
                .unwrap_or_else(|_| "hindsight_daemon=info,axum=warn".into()),
        )
        .init();

    let db = Db::open(&cfg.db_path())?;
    let token = config::load_or_create_token(&cfg)?;
    let cfg = Arc::new(cfg);

    // Local API: loopback only, never 0.0.0.0.
    let addr = SocketAddr::from((Ipv4Addr::LOCALHOST, cfg.port));
    let listener = tokio::net::TcpListener::bind(addr)
        .await
        .with_context(|| format!("binding {addr} (is another daemon already running?)"))?;
    tracing::info!(%addr, token_file = %cfg.token_path().display(), "local API listening");

    let state = api::AppState {
        db: db.clone(),
        token: Arc::from(token.as_str()),
        cfg: cfg.clone(),
        started: Instant::now(),
        today: Arc::new(recap::Today::new()?),
        history: Arc::new(history::History::new()?),
        account: Arc::new(account::Account::new()?),
        shutdown: Default::default(),
    };
    let shutdown = state.shutdown.clone();
    tokio::spawn(sync::run_loop(db.clone(), cfg.clone()));
    tokio::spawn(history::run_loop(
        db.clone(),
        cfg.clone(),
        state.history.clone(),
    ));
    presence::spawn(db.clone());
    watchdog::start();
    tokio::spawn(zed_agent::run_loop(db.clone()));

    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(async move {
            tokio::select! {
                _ = tokio::signal::ctrl_c() => {}
                // The app, replacing this daemon with its own newer one.
                _ = shutdown.notified() => {}
            }
        })
        .await?;

    // Seal whatever is pending so the chain head is current at shutdown.
    let _ = db.seal_pending();
    tracing::info!("shut down");
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn claude_code_hooks_that_cursor_runs_record_nothing() {
        let with = |vars: &'static [&'static str]| move |name: &str| vars.contains(&name);
        // Cursor running the hooks in ~/.claude/settings.json: its hook environment.
        let cursor_hook = with(&["CURSOR_VERSION", "CURSOR_PROJECT_DIR", "CLAUDE_PROJECT_DIR"]);
        assert!(run_by_another_agent(&Source::ClaudeCode, cursor_hook));
        // Cursor's own hooks are recorded.
        assert!(!run_by_another_agent(&Source::cursor_agent(), cursor_hook));
        // Claude Code itself, even started from Cursor's agent shell or a Cursor terminal.
        assert!(!run_by_another_agent(
            &Source::ClaudeCode,
            with(&["CLAUDE_PROJECT_DIR"])
        ));
        assert!(!run_by_another_agent(
            &Source::ClaudeCode,
            with(&["CURSOR_AGENT", "CURSOR_CONVERSATION_ID"])
        ));
    }
}
