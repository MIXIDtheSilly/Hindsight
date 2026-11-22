import { existsSync } from "node:fs";
import { homedir } from "node:os";
import { join } from "node:path";

import type { Plugin } from "@opencode/plugin";

import { makeSender } from "./emit.ts";
import { EVENT_TYPES, Tracker } from "./payload.ts";

const EXE = process.platform === "win32" ? "hindsight-daemon.exe" : "hindsight-daemon";

/** An app started from the dock or a launcher doesn't see the shell's PATH, so also look
 * where `cargo install` puts the daemon. */
function defaultCommand(): string {
  const cargo = join(homedir(), ".cargo", "bin", EXE);
  return existsSync(cargo) ? cargo : "hindsight-daemon";
}

const plugin: Plugin.Plugin = {
  id: "hindsight",
  async setup(ctx) {
    const option = ctx.options.command;
    const command =
      typeof option === "string" && option
        ? option
        : process.env.HINDSIGHT_DAEMON_BIN || defaultCommand();
    const send = makeSender(command);
    const tracker = new Tracker(ctx.location.directory);

    const stop = new AbortController();
    void (async () => {
      try {
        for await (const event of ctx.event.subscribe({
          types: [...EVENT_TYPES],
          signal: stop.signal,
        })) {
          for (const payload of tracker.event(event)) send(payload);
        }
      } catch {
        // The stream ends when the plugin unloads.
      }
    })();

    const before = await ctx.tool.hook("execute.before", (e) => {
      tracker.toolStarted(e.id);
    });
    const after = await ctx.tool.hook("execute.after", (e) => {
      try {
        send(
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
      await before.dispose();
      await after.dispose();
    };
  },
};

export default plugin;
