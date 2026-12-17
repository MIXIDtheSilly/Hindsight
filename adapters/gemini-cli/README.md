# Gemini CLI adapter

Hindsight learns about your [Gemini CLI](https://github.com/google-gemini/gemini-cli) activity
through its [hooks](https://geminicli.com/docs/hooks/). Each hook runs
`hindsight-daemon emit --source gemini-cli`, which reads the hook's JSON from stdin and records a
privacy-safe event in the local database. It prints nothing and always exits 0, so a hook can't
break the agent.

## Install

The Hindsight installer does this for you (see [INSTALL.md](../../INSTALL.md)), and so does
`hindsight-daemon connect`: it merges [`hooks.json`](hooks.json) into Gemini CLI's user
`settings.json` (`~/.gemini/settings.json`, or `$GEMINI_CLI_HOME/.gemini/settings.json`) with the
daemon's full path, next to any hooks you already have. Ours are named `hindsight`;
`hindsight-daemon disconnect` removes only those. Nothing has to be trusted.

Antigravity keeps its hooks in the same folder, in `config/hooks.json`. The two adapters never
touch each other's file.

By hand: copy the four events of [`hooks.json`](hooks.json) into the `hooks` of your
`settings.json`, with `command` set to the daemon's full path followed by
`emit --source gemini-cli` (on Windows Gemini CLI runs hooks through PowerShell, so call the path
with `&` and single quotes).

## What gets recorded

| Gemini CLI hook | Event |
| --- | --- |
| `BeforeAgent` | `prompt_submitted` (length and keyed hash) and `agent_run_started`. Only the run start for a headless `gemini -p` session or a subagent. |
| `BeforeTool` | nothing; it starts a stopwatch for the tool call |
| `AfterTool` | `tool_used`: tool name, duration, failed flag, keyed hash of the file, language, lines added and removed (`write_file`, `replace`) |
| `AfterAgent` | `agent_run_finished`: model, token counts and reply length, read from the session's chat file |

Prompt text, code, file paths and tool output are never stored. See
[the docs](../../docs/content/tools/gemini-cli.mdx) for details, including how a headless run is
told from you.
