import assert from "node:assert/strict";
import { test } from "node:test";

import { Tracker, type LooseEvent } from "../src/payload.ts";

const SECRETS = ["sk-live-secret", "hunter2", "private_module", "rm -rf /secret", "ses_secret123"];

function ev(type: string, data: object, directory = "/home/me/proj"): LooseEvent {
  return { type, location: { directory }, data };
}

const userPrompt = (session: string, text: string) =>
  ev("session.inbox.enqueued", {
    sessionID: session,
    inboxID: "msg_1",
    item: { type: "user", delivery: "steer", payload: { text, files: [] } },
  });

const step = (session: string, model: string, tokens: [number, number, number, number, number]) => [
  ev("session.step.started", { sessionID: session, model: { id: model, providerID: "anthropic" } }),
  ev("session.step.ended", {
    sessionID: session,
    finish: "stop",
    cost: 0.1,
    tokens: {
      input: tokens[0],
      output: tokens[1],
      reasoning: tokens[2],
      cache: { read: tokens[3], write: tokens[4] },
    },
  }),
];

function clock() {
  let t = 1_000;
  return { now: () => t, advance: (ms: number) => (t += ms) };
}

test("a prompt starts the run once, and the run ends with its tokens", () => {
  const t = new Tracker("/fallback");
  const all = [
    ...t.event(userPrompt("s1", "fix the bug")),
    ...t.event(ev("session.execution.started", { sessionID: "s1" })),
    ...step("s1", "claude-sonnet-5-5", [10, 20, 5, 300, 40]).flatMap((e) => t.event(e)),
    ...step("s1", "claude-sonnet-5-5", [1, 2, 0, 3, 0]).flatMap((e) => t.event(e)),
    ...t.event(ev("session.execution.succeeded", { sessionID: "s1" })),
  ];
  assert.deepEqual(
    all.map((p) => p.hook_event_name),
    ["UserPromptSubmit", "Stop"],
  );
  assert.equal(all[0].prompt, "fix the bug");
  assert.equal(all[0].cwd, "/home/me/proj");
  assert.deepEqual(all[1].agent_usage, {
    model: "claude-sonnet-5-5",
    input: 11,
    output: 27,
    cache_read: 303,
    cache_write: 40,
  });
});

test("a run nobody prompted is a bare run start", () => {
  const t = new Tracker("/fallback");
  const synthetic = ev("session.inbox.enqueued", {
    sessionID: "s1",
    inboxID: "m",
    item: { type: "synthetic", delivery: "queue", payload: { text: "background task done" } },
  });
  assert.deepEqual(t.event(synthetic), []);
  const start = t.event(ev("session.execution.started", { sessionID: "s1" }));
  assert.deepEqual(
    start.map((p) => p.hook_event_name),
    ["AgentRunStart"],
  );
  assert.equal(start[0].prompt, undefined);
});

test("a prompt queued mid-run does not swallow the next unprompted run", () => {
  const t = new Tracker("/fallback");
  t.event(userPrompt("s1", "one"));
  t.event(ev("session.execution.started", { sessionID: "s1" }));
  t.event(userPrompt("s1", "two, queued"));
  t.event(ev("session.execution.succeeded", { sessionID: "s1" }));
  const next = t.event(ev("session.execution.started", { sessionID: "s1" }));
  assert.deepEqual(
    next.map((p) => p.hook_event_name),
    ["AgentRunStart"],
  );
});

test("interrupted and failed runs end too, and an empty run reports no usage", () => {
  const t = new Tracker("/fallback");
  for (const type of ["interrupted", "failed"]) {
    t.event(ev("session.execution.started", { sessionID: "s1" }));
    const stop = t.event(ev(`session.execution.${type}`, { sessionID: "s1" }));
    assert.equal(stop.length, 1);
    assert.equal(stop[0].hook_event_name, "Stop");
    assert.equal("agent_usage" in stop[0], false);
  }
});

test("sessions do not share usage", () => {
  const t = new Tracker("/fallback");
  t.event(ev("session.execution.started", { sessionID: "a" }));
  t.event(ev("session.execution.started", { sessionID: "b" }));
  step("a", "claude-opus-5-5", [100, 0, 0, 0, 0]).forEach((e) => t.event(e));
  const b = t.event(ev("session.execution.succeeded", { sessionID: "b" }));
  assert.equal("agent_usage" in b[0], false);
  const a = t.event(ev("session.execution.succeeded", { sessionID: "a" }));
  assert.equal(a[0].agent_usage?.input, 100);
});

test("events for other things are ignored", () => {
  const t = new Tracker("/fallback");
  assert.deepEqual(t.event({ type: "config.updated", data: {} }), []);
  assert.deepEqual(t.event({ type: "session.execution.started" }), []);
  assert.deepEqual(t.event(ev("session.inbox.enqueued", { sessionID: "s", item: { type: "compaction" } })), []);
});

test("edit tools send the text to count, nothing else", () => {
  const c = clock();
  const t = new Tracker("/fallback", c.now);
  t.event(ev("session.execution.started", { sessionID: "s1" }, "/work/app"));
  t.toolStarted("call_1");
  c.advance(250);
  const p = t.toolFinished({
    tool: "edit",
    sessionID: "s1",
    id: "call_1",
    failed: false,
    input: { path: "/work/app/a.ts", oldString: "a", newString: "b", replaceAll: true, extra: "x" },
  });
  assert.equal(p.cwd, "/work/app");
  assert.equal(p.duration_ms, 250);
  assert.deepEqual(p.tool_input, { path: "/work/app/a.ts", oldString: "a", newString: "b" });
});

test("a failed edit sends no input, and a session never seen uses the plugin's directory", () => {
  const t = new Tracker("/fallback");
  const p = t.toolFinished({
    tool: "write",
    sessionID: "unknown",
    id: "c",
    failed: true,
    input: { path: "/x", content: "y" },
  });
  assert.equal(p.tool_input, undefined);
  assert.equal(p.cwd, "/fallback");
  assert.equal(p.duration_ms, undefined);
});

test("secrets other than the prompt and written text never reach the payloads", () => {
  const t = new Tracker("/fallback");
  const out = [
    ...t.event(ev("session.execution.started", { sessionID: "ses_secret123" })),
    t.toolFinished({
      tool: "shell",
      sessionID: "ses_secret123",
      id: "1",
      failed: false,
      input: { command: "rm -rf /secret && echo sk-live-secret", workdir: "/private_module" },
    }),
    t.toolFinished({
      tool: "read",
      sessionID: "ses_secret123",
      id: "2",
      failed: false,
      input: { path: "/home/me/private_module/.env" },
    }),
    t.toolFinished({
      tool: "grep",
      sessionID: "ses_secret123",
      id: "3",
      failed: false,
      input: { pattern: "hunter2" },
    }),
    t.toolFinished({
      tool: "mcp_vault_get",
      sessionID: "ses_secret123",
      id: "4",
      failed: false,
      input: { key: "hunter2" },
      result: "sk-live-secret",
    } as never),
  ];
  const json = JSON.stringify(out);
  for (const secret of ["sk-live-secret", "hunter2", "private_module", "rm -rf /secret"]) {
    assert.ok(!json.includes(secret), secret);
  }
  assert.ok(out.slice(1).every((p) => p.tool_input === undefined));
});
