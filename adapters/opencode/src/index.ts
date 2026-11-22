import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

import { makeSender } from "./emit.ts";
import type { Plugin } from "./opencode.ts";
import { EVENT_TYPES, TOOL_HOLD_MS, Tracker } from "./payload.ts";

const EXE = process.platform === "win32" ? "hindsight-daemon.exe" : "hindsight-daemon";

/** An app started from the dock or a launcher doesn't see the shell's PATH, so also look
 * where `cargo install` puts the daemon. */
function defaultCommand(): string {
  const cargo = join(homedir(), ".cargo", "bin", EXE);
  return existsSync(cargo) ? cargo : "hindsight-daemon";
}

const plugin: Plugin = {
  id: "hindsight",
  async setup(ctx) {
    const option = ctx.options.command;
    const command =
      typeof option === "string" && option
        ? option
        : process.env.HINDSIGHT_DAEMON_BIN || defaultCommand();
    const send = makeSender(command);
    const tracker = new Tracker(ctx.location.directory);
    const sendAll = (payloads: ReturnType<Tracker["event"]>) => {
      for (const payload of payloads) send(payload);
    };

    const stop = new AbortController();
    void (async () => {
      try {
        for await (const event of ctx.event.subscribe({
          types: [...EVENT_TYPES],
          signal: stop.signal,
        })) {
          sendAll(tracker.event(event));
        }
      } catch {
        // The stream ends when the plugin unloads.
      }
    })();

    // A tool call that finished before the event stream delivered its run's start waits for
    // that start (see `Tracker.toolFinished`); this sends any whose start never comes.
    const sweep = setInterval(() => sendAll(tracker.overdue()), TOOL_HOLD_MS / 2);
    sweep.unref?.();

    const before = await ctx.tool.hook("execute.before", (e) => {
      tracker.toolStarted(e.id);
    });
    const after = await ctx.tool.hook("execute.after", (e) => {
      try {
        sendAll(
          tracker.toolFinished({
            tool: e.tool,
            sessionID: e.sessionID,
            id: e.id,
            input: e.input,
            failed: e.status !== "completed",
          }),
        );
      } catch {
        // Recording must never fail a tool call.
      }
    });

    return async () => {
      stop.abort();
      clearInterval(sweep);
      sendAll(tracker.overdue(true));
      await before.dispose();
      await after.dispose();
    };
  },
};

export default plugin;
