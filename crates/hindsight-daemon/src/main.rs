//! Hindsight daemon: local collector + CLI.
//!
//! * `run`    – start the local API (127.0.0.1 only) and the background sync loop
//! * `emit`   – read an agent hook payload on stdin and record it (silent, always exit 0)
//! * `sync`   – upload new event batches to the server right now
//! * `status` – show what the daemon has collected
//! * `login`  – link this device to your Hindsight account (device-code flow)
//! * `git-hook` – record the commit just made (run by the `post-commit` hook)
//! * `install-git-hook` – add that hook to a repo
//!
//! Designed for old laptops: single-threaded runtime, a small SQLite cache, no screen
//! capture, and no work at all between events.

mod api;
mod byte;
mod config;
mod db;
mod editor;
mod git;
mod history;
mod hook;
mod login;
mod presence;
mod recap;
mod sync;
mod wakatime;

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
    /// Record an agent hook event read from stdin (prints nothing, always exits 0).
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
}

fn main() {
    let cli = Cli::parse();
    // `emit` runs inside agent hooks: anything on stdout would be injected into the
    // agent's context, and a non-zero exit would surface as a hook error. So it must
    // never print, never panic loudly and always exit 0.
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
            if let Some(project) = hook::project_from_cwd(&root.to_string_lossy()) {
                Db::open(&cfg.db_path())?.upsert_repo(&project, &root.to_string_lossy())?;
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

/// `claude -p` runs started by the daemon itself (day summaries) set this, so their hooks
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
    let input: hook::HookInput = serde_json::from_str(&raw).context("parsing hook JSON")?;

    let db = Db::open(&cfg.db_path())?;
    let hasher = db.hasher()?;
    let now = Utc::now();
    let mut events = hook::map_hook(&input, Source::parse(source), now, &hasher);
    let project = input.cwd.as_deref().and_then(hook::project_from_cwd);

    // A finished run: add the tokens it used. An agent with no transcript (OpenCode) counts
    // them itself; Claude Code's are read from the session transcript.
    let finished = events
        .iter_mut()
        .find(|e| e.kind == EventKind::AgentRunFinished);
    match (
        finished,
        &input.agent_usage,
        input.transcript_path.as_deref(),
    ) {
        (Some(fin), Some(u), _) => attach_usage(fin, &u.tokens(), u.model.clone()),
        (Some(fin), None, Some(path)) => {
            let key = format!(
                "transcript_offset:{}",
                fin.meta.session_hash.as_deref().unwrap_or("none")
            );
            let stored = db.kv_get(&key)?.and_then(|v| v.parse::<u64>().ok());
            // First read of this session: count only usage since we started seeing it (its
            // first event; this Stop itself if there is none). Earlier usage, or history a
            // resumed session carries over, belongs to no run recorded here.
            let since = match (stored, fin.meta.session_hash.as_deref()) {
                (None, Some(s)) => Some(
                    db.first_session_event(s, now - chrono::Duration::days(7))?
                        .unwrap_or(now),
                ),
                (None, None) => Some(now),
                (Some(_), _) => None,
            };
            let offset = stored.unwrap_or(0);
            if let Ok(u) = hook::transcript_usage(std::path::Path::new(path), offset, since) {
                db.kv_set(&key, &u.next_offset.to_string())?;
                attach_usage(fin, &u.tokens, u.model);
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

    // Learn where the project's repo is, and add the commit hook once per repo.
    if let (Some(p), Some(root)) = (
        &project,
        input
            .cwd
            .as_deref()
            .and_then(|c| git::repo_root(std::path::Path::new(c))),
    ) {
        let root_s = root.to_string_lossy().into_owned();
        if db.repo_root(p)?.as_deref() != Some(root_s.as_str()) {
            db.upsert_repo(p, &root_s)?;
        }
        let checked = format!("git_hook_checked:{root_s}");
        if git::auto_install_enabled() && db.kv_get(&checked)?.is_none() {
            db.kv_set(&checked, "1")?;
            if let Ok(exe) = std::env::current_exe() {
                let _ = git::install_hook(&root, &exe);
            }
        }
    }
    Ok(())
}

/// Put a finished run's token counts and model id on its event.
fn attach_usage(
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

/// Run by the `post-commit` hook from the repo's top directory.
fn git_hook() -> Result<()> {
    let cfg = Config::load()?;
    let cwd = std::env::current_dir()?;
    let root = git::repo_root(&cwd).unwrap_or(cwd);
    // Claude Code's shell sets CLAUDECODE and OpenCode's sets OPENCODE_SESSION_ID: then the
    // agent made this commit, not you.
    let agent = git::agent_from_env(|name| std::env::var_os(name).is_some());
    let mut event = git::commit_event(&root, Utc::now(), agent);
    let db = Db::open(&cfg.db_path())?;
    if let Some(p) = &event.project {
        db.upsert_repo(p, &root.to_string_lossy())?;
        // Who wrote the lines this commit adds: the agent (its editing tools left a keyed
        // hash of each line) or not. Lines and hashes stay here; only the counts are kept.
        if let Some(lines) = git::added_lines(&root) {
            let hasher = db.hasher()?;
            let hashes: Vec<String> = lines.iter().map(|l| hook::line_hash(&hasher, l)).collect();
            let agent = db.agent_written(p, &hashes)?;
            let by_agent = hashes.iter().filter(|h| agent.contains(*h)).count();
            let count = |n: usize| u32::try_from(n).unwrap_or(u32::MAX);
            event.meta.agent_lines = Some(count(by_agent));
            event.meta.own_lines = Some(count(hashes.len() - by_agent));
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
                .unwrap_or_else(|_| "hindsight_daemon=info".into()),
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
    };
    tokio::spawn(sync::run_loop(db.clone(), cfg.clone()));
    tokio::spawn(history::run_loop(
        db.clone(),
        cfg.clone(),
        state.history.clone(),
    ));
    if presence::enabled() {
        tokio::spawn(presence::run_loop(db.clone()));
    }

    axum::serve(listener, api::router(state))
        .with_graceful_shutdown(async {
            let _ = tokio::signal::ctrl_c().await;
        })
        .await?;

    // Seal whatever is pending so the chain head is current at shutdown.
    let _ = db.seal_pending();
    tracing::info!("shut down");
    Ok(())
}
