# Hindsight

An open-source time tracker for [Hack Club](https://hackclub.com) that counts **both hand
coding and AI-assisted work**, and only while *you* are paying attention.

A small desktop mascot, **Byte** (a cat), pops up now and then while your AI agent is running
and you've gone quiet, and asks one short question about what it's doing. Answering proves you
are following along, and keeps the clock running. Walk away, or just sit and scroll while the
agent builds everything, and the clock stops, however long the agent keeps going.

Licensed under the [GNU AGPLv3](LICENSE).

## How time is counted

Every *human signal* (a prompt, editor activity, a diff review, answering Byte, browser
research, a commit, or keyboard/mouse input while your agent's app is the focused window)
opens or extends an **attention window** of 35 seconds. Switching to another app or
minimizing the agent closes the window immediately.

- **Hands-on**: you were typing, clicking or prompting. It is the time between consecutive
  human signals, as long as the gap is within the window and you didn't switch away.
- **Watching**: the agent was working and you were there, hands off. It is agent run time
  inside an open window that isn't already Hands-on, and it only counts if you **react
  within 20 seconds** afterwards (answer the agent, scroll its output, review the diff).
  Someone watching reacts quickly; someone on their phone comes back minutes later.
- **Unattended**: the agent was working and nobody was there. It is shown, never counted.
- **One agent at a time**: nobody reviews two agents at once. When runs overlap, only the
  session you prompted most recently is credited; the other one's overlap is Unattended.
- **Contribution**: being there isn't the same as working. Keyboard and mouse input proves
  you're at the computer, but time only counts **within 5 minutes of a contribution**, before
  or after it: a prompt, an edit in your editor, a diff review, an answer to Byte, browser
  research or your own commit. Scrolling while the agent one-shots a project earns 5 minutes,
  not the hour it took. Byte asks a question shortly before those 5 minutes run out while an
  agent is working, so if you are following along, answering keeps your time counting.
  - A **quick reply** (a prompt or answer under 20 characters, like "continue" or "ok")
    only reaches 1 minute either side, so typing "continue" every few minutes doesn't keep
    the clock running.
  - An **edit** means typing in a file, as the [VS Code extension](adapters/vscode/README.md)
    counts it: keystrokes, not pastes, completions or a held-down key. Fewer than 20
    keystrokes are a quick reply. Opening files or moving the cursor around only shows
    you're there, like scrolling.
  - A **diff review** counts once per diff, after 15 seconds on screen with some scrolling.
  - **Reading** a finished result counts for as long as it takes to read, even without a
    contribution: about 4 output tokens per second, from 30 seconds up to 5 minutes.
- **Effort** is Hands-on plus Watching. **Total** is Effort plus Unattended.
- A run that never reports "finished" (for example you interrupted Claude Code) is closed at
  your next prompt or shortly after the agent's last activity.

**The server does the counting.** Your computer uploads its events and the server computes
all of the above with one set of rules for everyone, across all your devices together (so two
computers can't count the same minutes twice, and switching apps on one doesn't stop the
clock on the other). A modified client can't report hours it didn't
earn. When the server can't be reached, the app shows a local estimate and says so.

Next to the time, the dashboard shows how the work went, so a project you fought through looks
different from one the agent wrote in one go:

- **Code by you**: of the lines your commits add to code files, the share the agent didn't
  write with its editing tools (you wrote them, or reworked what it wrote).
- **Rework rounds**: prompts that sent the agent back to change a file it had already changed
  that day. The agent revising its own work in one go doesn't count; you looking at the result
  and asking for another pass does.
- **AI code kept** and **reprompts per session**, as before.

The exact rules, with tests for overlapping windows, idle gaps and agents that outlive the
window, live in [`crates/hindsight-core/src/attention.rs`](crates/hindsight-core/src/attention.rs).

## Privacy

- **Prompt text and code are never stored.** Events carry only lengths, a typed-vs-pasted
  ratio and keyed hashes. The event metadata type has no field that can hold content, and
  unknown fields are rejected.
- **Events are uploaded.** So the server can do the counting, the daemon uploads your
  events: what happened (prompt sent, agent started, input in the agent app, focus lost...)
  and when, the project name, tool names, language, line counts, lengths and keyed hashes.
  This is a moment-by-moment timeline of your activity, which the server can see. It never
  includes prompt text, code, file paths or command lines. The server rejects any event with
  a field it doesn't know, so nothing else can be smuggled in.
- **What you write to Byte is uploaded as text.** Your answers to Byte's questions and the
  notes you write are the one thing sent word for word, so they're part of your history.
  Only you (your own signed-in devices) can read them back; they never appear in public
  stats or your public profile. Text is refused on any other kind of event.
- **No screen capture.** "Add snapshot" is a manual marker. When the project's repo is
  known it also records the branch name, the abbreviated commit hash and how many files have
  uncommitted changes, so you can find your way back. Branch names are the only other text
  that travels, and only on snapshots and commits.
- **Commits.** The daemon adds a `post-commit` hook to each repo the agent works in (never
  over a hook the repo already has; set `HINDSIGHT_GIT_HOOK=off` to stop it, or run
  `hindsight-daemon install-git-hook` yourself). It records the time, project, branch,
  abbreviated hash and line counts, including how many of the added lines the agent wrote.
  To tell, the hook reads the commit's added lines on your computer and compares their keyed
  hashes with the agent's (file names only to skip lockfiles); the lines, hashes and names are
  never stored or uploaded, only the two counts. Commit messages are never read.
  Commits made from inside Claude Code or OpenCode are marked as the agent's and don't count as
  you being there.
- **Tokens.** When a Claude Code run finishes, the daemon reads the session transcript for
  its token counts and model id only, to show what the agent would cost at API prices.
  OpenCode keeps no transcript file: its plugin counts the run's tokens itself and sends the
  same numbers and model id, nothing else.
- **Kept AI code: only the counts travel.** Keyed hashes of the lines the agent adds are kept
  in a local-only table, with each project's repo location. A week later the daemon checks
  whether those lines are still in the repo. The hashes and repo locations never leave your
  computer; only the result does: per project and hour, how many lines were checked and how
  many were kept.
- **Day summaries use your own Claude.** Once a day the daemon can run `claude -p` (your
  Claude Code, your account) with a finished day's numbers, project names and your notes to
  get a one-line summary. Turn it off in Settings. Those runs record nothing.
- **Everything on the dashboard is on the server.** Besides the events, each sync uploads
  the kept-code counts, the day summaries and your dashboard settings (plan cost, summaries
  on or off) when they change. The server rolls up each of your computers' days from its
  events, and every dashboard adds in the others', so all your computers show the same
  prompts, tokens, commits, languages, timeline and notes. Like your check-ins, only your
  own devices can read any of it back.
- **The editor extension counts keystrokes, not keys.** It sends the daemon how many
  keystrokes changed a file and the file's path. The daemon names the project and language
  from the path, then keeps only a keyed hash of it. See
  [`adapters/vscode`](adapters/vscode/README.md).
- **Presence is a timer, not a keylogger.** Every 5 seconds the daemon asks the OS how long
  it has been since the last keyboard or mouse input, and whether the focused app is one of
  your agent apps (terminals, editors, Claude, OpenCode). The app name is compared
  against that list and thrown away. Only the yes/no answer and the idle duration are used,
  never which keys or what is on screen. It is what lets reading the agent's output count as
  effort. Set `HINDSIGHT_AGENT_APPS=code,windowsterminal,...` to replace the app list, or
  `HINDSIGHT_PRESENCE=off` to turn presence off. Run `hindsight-daemon presence` to watch
  what it sees, live, without recording anything.
- **Presence on Linux** depends on the desktop. X11 sessions, KDE Plasma, Sway and Hyprland
  report both the idle time and the focused app (on KDE under Wayland, through a small KWin
  script the daemon loads). GNOME reports the idle time, but only tells apps which window
  is focused after `gsettings set org.gnome.shell introspect true`; until then, input in any
  app counts. Other Wayland desktops report the idle time if they support
  `ext-idle-notify-v1`.
- Events are sealed into a blake3 hash chain (`blake3(prev_hash || canonical_json(events))`).
  The server only accepts a batch that links onto the one before it and matches its hash,
  and stamps each with its own clock, so uploaded history can't be rewritten.

## Architecture

```
  Claude Code hooks ─┐
  OpenCode plugin    ┤
  VS Code extension  ┼─▶  hindsight-daemon  (one small Rust binary)
  WakaTime (legacy) ─┘     │  SQLite: events + hash-chained batches
                           │  local API on 127.0.0.1 (token file)
        Byte popup, tray   │
  apps/desktop (Tauri) ◀───┤
                           │  every minute: new hash-chained event batches
                           ▼
                    hindsight-server  (axum + Postgres)
                      ├─ Hack Club Auth login, device-code login for daemons
                      ├─ /api/v1/batches (verify chain, store events, compute time)
                      ├─ /api/v1/extras (kept-code counts, day summaries, settings)
                      ├─ /api/v1/history (per-day time, kept code, summaries)
                      ├─ /api/v1/rollups (your other devices' days for the dashboard)
                      ├─ /api/v1/recap, /api/v1/users/{name}/stats (WakaTime-shaped)
                      └─ /ws live dashboard updates
```

| Path                       | What it is                                                                 |
| -------------------------- | -------------------------------------------------------------------------- |
| `crates/hindsight-core`    | Event schema, privacy helpers, hash chain, attention windows, API types    |
| `crates/hindsight-daemon`  | Local collector and CLI: `run`, `emit`, `status`, `login`                  |
| `crates/hindsight-server`  | Central API, migrations, Hack Club Auth                                    |
| `apps/desktop`             | Tauri v2 + SvelteKit: tray, Byte popup, recap                              |
| `adapters/claude-code`     | Hook config and install guide for Claude Code                              |
| `adapters/opencode`        | Plugin and install guide for OpenCode                                      |
| `adapters/vscode`          | VS Code extension: edits and diff reviews                                  |

## Run it locally

Prerequisites: Rust (stable, installed by `rust-toolchain.toml`), Node 20+, Docker.

```sh
# 1. Postgres
docker compose up -d

# 2. Server (applies migrations on startup)
cp .env.example .env            # then fill in the Hack Club Auth values, see below
cargo run -p hindsight-server   # http://localhost:8080  (GET /health)

# 3. Daemon
cargo run -p hindsight-daemon -- run          # local API on 127.0.0.1:5292
cargo run -p hindsight-daemon -- login        # link this device (device-code flow)
cargo run -p hindsight-daemon -- status

# 4. Desktop app (tray icon, Byte popup, recap)
cd apps/desktop
npm install
npm run tauri dev
```

Then install the [Claude Code adapter](adapters/claude-code/README.md) (or the
[OpenCode plugin](adapters/opencode/README.md)) so your prompts and tool use reach the daemon, and the [VS Code extension](adapters/vscode/README.md) so your own
edits and diff reviews count.

### Hack Club Auth

Create an app in the Hack Club Auth developer apps page, set its redirect URI to
`http://localhost:8080/auth/callback`, and put the client id and secret in `.env`
(`HCA_CLIENT_ID`, `HCA_CLIENT_SECRET`). Hindsight requests the scopes
`openid profile slack_id verification_status`.

Without an app you can still develop against the server by creating a user and approving a
pending device code by hand:

```sh
docker compose exec postgres psql -U hindsight -d hindsight -c \
  "INSERT INTO users (hca_id, username, public_profile) VALUES ('ident!dev', 'dev', true);
   UPDATE device_codes SET status = 'approved',
          user_id = (SELECT id FROM users WHERE username = 'dev')
   WHERE status = 'pending';"
```

### WakaTime / Hackatime editor plugins (legacy)

Prefer the [VS Code extension](adapters/vscode/README.md). The WakaTime endpoint stays for
other editors for now, but heartbeats only say a file was saved or touched, not how much you
typed, and `~/.wakatime.cfg` holds one `api_url`, so pointing it here stops your real
WakaTime / Hackatime tracking. To use it anyway:

```ini
[settings]
api_url = http://127.0.0.1:5292/api
api_key = <contents of the daemon's local-token file>
```

`hindsight-daemon status` prints the data directory that holds `local-token`.

### Checks

```sh
cargo fmt --all --check
cargo clippy --workspace --all-targets -- -D warnings
cargo test --workspace      # set DATABASE_URL to also run the Postgres integration test
```

## Deploy

[`deploy/`](deploy/README.md) has a Docker Compose stack (server, Postgres, daily backups)
and a step-by-step guide for running it with Portainer behind HTTPS. The server image is
built by GitHub Actions and published to ghcr.io.

## Status

This is the initial scaffold. Working: the event schema, hash chain, attention crediting, the
daemon (collector, local API, legacy WakaTime heartbeats, sync, login), the server
(migrations, device login, sync, stats, WebSocket), the Claude Code hooks, the VS Code
extension, and the tray/Byte/dashboard app with history, languages, tools, steering, kept AI
code, token cost, commits and day summaries. Byte's questions fit what the agent is doing
(editing, running commands, exploring or delegating), judged from its tool names alone.
Still to do:
evidence uploads and submissions, per-language and per-editor breakdowns in public stats,
packaging and auto-start, and more adapters.
