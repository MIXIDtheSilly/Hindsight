# GitHub Copilot adapter

Typing in VS Code is recorded by the [VS Code extension](../vscode/README.md). This adapter
records Copilot's **agent**: agent mode in VS Code and the Copilot CLI, which run the same
[Copilot hooks](https://docs.github.com/en/copilot/reference/hooks-reference) (in preview). Each hook runs
`hindsight-daemon emit --source copilot`, which reads the hook's JSON from stdin, records a
privacy-safe event in the local database, and prints nothing (Copilot reads a hook's output
as an answer, and an empty one is the safe one).

Copilot's hooks are in **preview**, so their payloads may change. The daemon reads them
loosely: a payload it doesn't recognise records nothing and never gets in Copilot's way.

## Install

The Hindsight installer does this for you (see [INSTALL.md](../../INSTALL.md)), and so does
`hindsight-daemon connect`: if Copilot is installed (`~/.copilot` exists, or VS Code has the
Copilot Chat extension) it writes [`hooks.json`](hooks.json), with the daemon's full path
filled in, to `hooks/hindsight.json` in Copilot's folder (`$COPILOT_HOME` or `~/.copilot`).
Copilot runs every `.json` file in that folder, so this one is Hindsight's alone: nothing of
yours is merged or edited, and a `hindsight.json` that isn't Hindsight's is left as it is.
`hindsight-daemon disconnect` deletes it.

By hand: copy [`hooks.json`](hooks.json) to `~/.copilot/hooks/hindsight.json` and replace each
`hindsight-daemon` with the daemon's full path, written as the existing entries are (quoted for
`bash`, `& '...'` for `powershell`).

The events are named in PascalCase on purpose. Copilot sends hooks named that way Claude
Code's field names (`hook_event_name`, `session_id`, `tool_name`, `tool_input`...), while
camelCase ones get camelCase fields with no event name. The daemon understands both.

Check that events arrive:

```sh
hindsight-daemon status
```

`events` should grow as you prompt Copilot's agent.

## What gets recorded

| Hook                 | Hindsight event(s)                    | Recorded                                                     |
| -------------------- | ------------------------------------- | ------------------------------------------------------------ |
| `UserPromptSubmit`   | `PromptSubmitted` + `AgentRunStarted` | prompt **length** and a keyed **hash**; a subagent's task only starts a run |
| `PostToolUse`        | `ToolUsed`                            | tool name; for a file, its language and path **hash**; for an edit, lines +/- |
| `PostToolUseFailure` | `ToolUsed` that failed                | the same; never the error                                    |
| `Stop`               | `AgentRunFinished`                    | model, tokens and **reply length**, from the session log (below) |
| none                 | `AgentRunFinished` that you stopped   | found in the session log at your next prompt (below)         |

Copilot's tools are renamed for counting lines: `replace_string_in_file`, the CLI's `edit` and
`str_replace` become `Edit`; `create_file` and `create` become `Write`;
`insert_edit_into_file` becomes an `Edit` that only adds lines (the `...existing code...`
markers it writes are not counted); `multi_replace_string_in_file` becomes `MultiEdit`
(credited to the first file it changes); `apply_patch` stays. Every other tool keeps its name
and passes on only the file it names. Relative paths (the CLI's) are made absolute from the
hook's `cwd`, so their hash is the one the editor reports for the same file.

**The session log.** The hooks carry no model, tokens, durations or stops. Copilot's runtime
(VS Code's Copilot agent runs the CLI's) logs each session to
`session-state/<session id>/events.jsonl` in Copilot's folder, and the daemon reads it
read-only, from where it got to last (kept per session, as a keyed hash, in the local database):

- on `Stop`: the lines since, for the last `session.usage_record`s (model, `inputTokens`,
  `outputTokens`, `cacheReadTokens`, `cacheWriteTokens`; Copilot counts cached tokens inside
  `inputTokens`, so they are taken out of it) and the length of each `assistant.message`;
- on `PostToolUse`: that call's `tool.execution_start` and `tool.execution_complete` times,
  for `duration_ms`;
- on `UserPromptSubmit`: any `abort` event since, each becoming a finished run with
  `interrupts: 1` at the time it happened, with what it used. Pressing Stop runs no hook
  (not even `Stop`), so this is the only way to know. A session the daemon hadn't recorded
  anything of before an `abort` doesn't get one.

Seen in VS Code 1.149. The log is Copilot's own format: when it can't be found or read, the
run just has no usage, duration or stop.

Never read: a tool's result, an error message, the prompt's text beyond its length and hash,
`transcript_path`.

## Known gaps

- VS Code's older **Local** agent finds hooks in its own places and isn't connected by this file.
- VS Code's setting "Chat: Use Claude Hooks" lets the Local agent also run Claude's hooks, so
  with it on and Claude Code connected, Local agent runs are recorded as Claude Code.
- Copilot doesn't say whether a person typed a prompt, so a prompt to a headless `copilot -p`
  counts as a prompt.
