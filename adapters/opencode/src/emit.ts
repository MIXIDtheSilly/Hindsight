import { spawn } from "node:child_process";

import type { Payload } from "./payload.ts";

const EMIT_TIMEOUT_MS = 5_000;

/**
 * Hand payloads to `hindsight-daemon emit --source opencode`, one process at a time and in
 * order, so a prompt is recorded before the tool calls it caused. Never throws, never
 * prints: a missing daemon must not disturb OpenCode.
 */
export function makeSender(command: string): (payload: Payload) => void {
  let tail: Promise<void> = Promise.resolve();
  return (payload) => {
    const body = JSON.stringify(payload);
    tail = tail.then(() => run(command, body)).catch(() => undefined);
  };
}

function run(command: string, body: string): Promise<void> {
  return new Promise((resolve) => {
    try {
      const child = spawn(command, ["emit", "--source", "opencode"], {
        stdio: ["pipe", "ignore", "ignore"],
        windowsHide: true,
      });
      const timer = setTimeout(() => child.kill(), EMIT_TIMEOUT_MS);
      const done = () => {
        clearTimeout(timer);
        resolve();
      };
      child.on("error", done);
      child.on("close", done);
      child.stdin.on("error", () => undefined);
      child.stdin.end(body);
    } catch {
      resolve();
    }
  });
}
