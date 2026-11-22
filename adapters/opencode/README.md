# OpenCode adapter

Hindsight learns about your [OpenCode](https://opencode.ai) activity through a server plugin.
The plugin listens to OpenCode's events and tool hooks and runs
`hindsight-daemon emit --source opencode` with a small JSON payload, which records a
privacy-safe event in the local database. It is the OpenCode counterpart of the
[Claude Code hooks](../claude-code/README.md), and the events are the same.

The plugin targets the OpenCode 2 plugin API (`@opencode/plugin` 2.x). It has no runtime
dependencies: there is nothing to `npm install` to use it.

## Install

1. Install `hindsight-daemon` and make sure it is on the `PATH` of the shell you start
   OpenCode from (`cargo install --path crates/hindsight-daemon` from the repo root). The
   plugin also looks in `~/.cargo/bin`, so an app started from the dock or a launcher finds
   it. If it lives elsewhere, set `HINDSIGHT_DAEMON_BIN`.
2. Link this directory into OpenCode's global plugins directory, from the repo root:

   ```sh
   mkdir -p ~/.config/opencode/plugins
   ln -s "$PWD/adapters/opencode" ~/.config/opencode/plugins/hindsight
   ```

   OpenCode loads plugins from that directory on its own. To load the plugin for one
   project only, link it into that project's `.opencode/plugins/` instead. On Windows, copy
   the directory instead of linking it.
3. Restart OpenCode.
4. Check that events arrive:

   ```sh
   hindsight-daemon status
   ```

   `events` should grow as you prompt OpenCode, and the dashboard's Settings page lists
   OpenCode under Connections.

## What gets recorded

| OpenCode                                              | Hindsight event(s)                    | Recorded                                                                 |
| ----------------------------------------------------- | ------------------------------------- | ------------------------------------------------------------------------ |
| a prompt the agent takes (`session.inbox.delivered`)  | `PromptSubmitted` + `AgentRunStarted` | prompt **length** and a keyed **hash**                                   |
| a run nobody prompted (`session.execution.started`)   | `AgentRunStarted`                     | nothing else                                                             |
| a finished tool call (`execute.after` tool hook)      | `ToolUsed`                            | tool name, duration, language, lines +/-, path **hash** (editing tools)  |
| a run's end (`session.execution.succeeded`, `failed`, `interrupted`) | `AgentRunFinished`     | token counts and the model id                                            |

A prompt counts from when OpenCode hands it to the agent, not from when you send it. A
prompt you send while the agent works waits: a `steer` until the next step, a `queue` until
the work in hand is done. A prompt you cancel before then is never recorded. Messages
OpenCode adds itself (a finished background task, compaction) are not prompts and are not a
sign you were there. Unlike Claude Code, OpenCode reports interrupted runs, so they end at
once.

**Never stored:** prompt text, file paths, file contents, command lines, tool output, or
assistant messages. Session ids are hashed with a per-device random key. The project name is
the directory name of your git root.

What the plugin sends to the daemon, on your computer only, over a pipe:

- the text of your prompt, so the daemon can count and hash it;
- for the `edit`, `write` and `patch` tools: the path and the text written or replaced, so
  the daemon can count lines, name the language, hash the path and remember keyed hashes of
  the lines the agent wrote (to see later how many you kept, as with Claude Code);
- for every other tool (`shell`, `read`, `grep`, MCP tools ...): only its name;
- the token counts OpenCode reports for the run, and the model id. Reasoning tokens are
  added to output tokens.

The pure logic that decides this is in [`src/payload.ts`](src/payload.ts), and
[`test/payload.test.ts`](test/payload.test.ts) checks that commands, file reads and tool
arguments never reach the daemon. The daemon side is tested in
`crates/hindsight-daemon/src/hook.rs`, including that none of it reaches the stored events.

## Commits

Hindsight installs a `post-commit` git hook in the repos you work in. OpenCode's shell tool
sets `OPENCODE_SESSION_ID`, so a commit the agent makes is recorded as the agent's and
doesn't count as you being there. A commit you type in a terminal you opened in OpenCode is
yours: that terminal may carry `OPENCODE`, but not the session id.

## Plugin behaviour you can rely on

- `emit` prints nothing and always exits 0, and the plugin ignores its result. A missing
  daemon, a failing `emit` or a timeout never slows or fails an OpenCode tool call, and the
  plugin never writes to the terminal.
- `emit` calls run one at a time, in order, each with a 5 second timeout.
- `emit` writes straight to the local SQLite database, so it works whether or not
  `hindsight-daemon run` is running.
- The plugin keeps a little per open session in memory: the run's token counts, and the
  text of a prompt between you sending it and the agent taking it. Nothing is written to
  disk.
- Tool hooks run at once, but OpenCode's events arrive a moment later. A tool call that
  finishes before its run's start has arrived waits for it (at most 2 seconds), so the
  daemon always sees a run start before its tool calls.
- OpenCode loads the plugin once per location (OpenCode Desktop's home folder, each
  project), and each copy records only its own location's sessions, so nothing is counted
  twice.

## Troubleshooting

- *No events:* run `hindsight-daemon status` and check `emit.log` in the data directory
  shown there. Make sure `hindsight-daemon` resolves in the environment OpenCode runs in
  (an app started from the dock or a launcher doesn't read your shell's `PATH`: set
  `HINDSIGHT_DAEMON_BIN` to the full path unless it is in `~/.cargo/bin`).
- *Test the daemon side by hand:*

  ```sh
  echo '{"hook_event_name":"Stop","session_id":"test","cwd":"."}' | hindsight-daemon emit --source opencode
  hindsight-daemon status
  ```

## Development

```sh
cd adapters/opencode
npm install
npm run check   # types
npm test        # Node 22.18 or newer
```

[`src/opencode.ts`](src/opencode.ts) declares the slice of the `@opencode/plugin` API the
plugin uses, so checking types doesn't install OpenCode's ~270 dependencies. When targeting
a new OpenCode release, check that slice against the real package:
`npm install --no-save @opencode/plugin@<version>`, then assign the plugin to its
`Plugin.Plugin` type.
