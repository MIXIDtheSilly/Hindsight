import assert from "node:assert/strict";
import { test } from "node:test";

import { TOOL_HOLD_MS, Tracker, type LooseEvent, type Payload } from "../src/payload.ts";

const DIR = "/home/me/proj";

function ev(type: string, data: object, directory = DIR): LooseEvent {
  return { type, location: { directory }, data };
}

/** As in OpenCode, a run's start and end and an inbox delivery name no location. */
const bare = (type: string, sessionID: string, extra: object = {}): LooseEvent => ({
  type,
  data: { sessionID, ...extra },
});

const enqueue = (session: string, inboxID: string, text: string, delivery = "queue") =>
  ev("session.inbox.enqueued", {
    sessionID: session,
    inboxID,
    item: { type: "user", delivery, payload: { text, files: [] } },
  });

const deliver = (session: string, inboxID: string) =>
  bare("session.inbox.delivered", session, { inboxID });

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

const names = (ps: Payload[]) => ps.map((p) => p.hook_event_name);

const tool = (sessionID: string, id: string, name = "shell") => ({
  tool: name,
  sessionID,
  id,
  input: {},
  failed: false,
});

test("a prompt starts the run once, and the run ends with its tokens", () => {
  const t = new Tracker(DIR);
  const all = [
    ...t.event(enqueue("s1", "m1", "fix the bug")),
    ...t.event(bare("session.execution.started", "s1")),
    ...t.event(deliver("s1", "m1")),
    ...step("s1", "claude-sonnet-5-5", [10, 20, 5, 300, 40]).flatMap((e) => t.event(e)),
    ...step("s1", "claude-sonnet-5-5", [1, 2, 0, 3, 0]).flatMap((e) => t.event(e)),
    ...t.event(bare("session.execution.succeeded", "s1")),
  ];
  assert.deepEqual(names(all), ["UserPromptSubmit", "Stop"]);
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
  const t = new Tracker(DIR);
  const synthetic = ev("session.inbox.enqueued", {
    sessionID: "s1",
    inboxID: "m",
    item: { type: "synthetic", delivery: "queue", payload: { text: "background task done" } },
  });
  assert.deepEqual(t.event(synthetic), []);
  const start = t.event(bare("session.execution.started", "s1"));
  assert.deepEqual(names(start), ["AgentRunStart"]);
  assert.equal(start[0].prompt, undefined);
  assert.deepEqual(t.event(deliver("s1", "m")), []);
});

test("a prompt queued mid-run starts the next run, not a run inside this one", () => {
  const t = new Tracker(DIR);
  const all = [
    ...t.event(enqueue("s1", "m1", "one")),
    ...t.event(bare("session.execution.started", "s1")),
    ...t.event(deliver("s1", "m1")),
    // Sent while the agent works on "one"; OpenCode holds it until that is done.
    ...t.event(enqueue("s1", "m2", "two, queued")),
    ...t.event(bare("session.execution.succeeded", "s1")),
    ...t.event(bare("session.execution.started", "s1")),
    ...t.event(deliver("s1", "m2")),
    ...t.event(bare("session.execution.succeeded", "s1")),
  ];
  assert.deepEqual(names(all), ["UserPromptSubmit", "Stop", "UserPromptSubmit", "Stop"]);
  assert.deepEqual(
    all.filter((p) => p.prompt !== undefined).map((p) => p.prompt),
    ["one", "two, queued"],
  );
});

test("a prompt that steers a run counts from when the agent takes it", () => {
  const t = new Tracker(DIR);
  const all = [
    ...t.event(enqueue("s1", "m1", "one")),
    ...t.event(bare("session.execution.started", "s1")),
    ...t.event(deliver("s1", "m1")),
    ...t.event(enqueue("s1", "m2", "also do this", "steer")),
    // Not yet: OpenCode delivers a steer at the next step boundary.
    ...t.event(deliver("s1", "m2")),
    ...t.event(bare("session.execution.succeeded", "s1")),
  ];
  assert.deepEqual(names(all), ["UserPromptSubmit", "UserPromptSubmit", "Stop"]);
  // The next run nobody prompted is still seen as one.
  assert.deepEqual(names(t.event(bare("session.execution.started", "s1"))), ["AgentRunStart"]);
});

test("one execution can take several queued prompts in turn", () => {
  const t = new Tracker(DIR);
  const all = [
    ...t.event(enqueue("s1", "m1", "one")),
    ...t.event(enqueue("s1", "m2", "two")),
    ...t.event(bare("session.execution.started", "s1")),
    ...t.event(deliver("s1", "m1")),
    ...t.event(deliver("s1", "m2")),
    ...t.event(bare("session.execution.succeeded", "s1")),
  ];
  assert.deepEqual(names(all), ["UserPromptSubmit", "UserPromptSubmit", "Stop"]);
});

test("a cancelled prompt is never recorded, and a run that waited on it goes on unprompted", () => {
  const t = new Tracker(DIR);
  assert.deepEqual(t.event(enqueue("s1", "m1", "never mind")), []);
  assert.deepEqual(t.event(bare("session.execution.started", "s1")), []);
  assert.deepEqual(names(t.event(bare("session.inbox.cancelled", "s1", { inboxID: "m1" }))), [
    "AgentRunStart",
  ]);
  assert.deepEqual(t.event(deliver("s1", "m1")), []);
});

test("interrupted and failed runs end too, and an empty run reports no usage", () => {
  const t = new Tracker(DIR);
  for (const type of ["interrupted", "failed"]) {
    t.event(ev("session.execution.started", { sessionID: "s1" }));
    const stop = t.event(ev(`session.execution.${type}`, { sessionID: "s1" }));
    assert.equal(stop.length, 1);
    assert.equal(stop[0].hook_event_name, "Stop");
    assert.equal("agent_usage" in stop[0], false);
  }
});

test("sessions do not share usage", () => {
  const t = new Tracker(DIR);
  t.event(ev("session.execution.started", { sessionID: "a" }));
  t.event(ev("session.execution.started", { sessionID: "b" }));
  step("a", "claude-opus-5-5", [100, 0, 0, 0, 0]).forEach((e) => t.event(e));
  const b = t.event(ev("session.execution.succeeded", { sessionID: "b" }));
  assert.equal("agent_usage" in b[0], false);
  const a = t.event(ev("session.execution.succeeded", { sessionID: "a" }));
  assert.equal(a[0].agent_usage?.input, 100);
});

test("events for other things are ignored", () => {
  const t = new Tracker(DIR);
  assert.deepEqual(t.event({ type: "config.updated", data: {} }), []);
  assert.deepEqual(t.event({ type: "session.execution.started" }), []);
  assert.deepEqual(
    t.event(ev("session.inbox.enqueued", { sessionID: "s", inboxID: "c", item: { type: "compaction" } })),
    [],
  );
});

test("each location's plugin instance records only that location's sessions", () => {
  // OpenCode Desktop loads the plugin for the home folder and for the project, and both
  // instances see every event. Only the project's instance may record the project's runs.
  const home = new Tracker("/home/me");
  const project = new Tracker(DIR);
  const run = [
    enqueue("s1", "m1", "fix it"),
    bare("session.execution.started", "s1"),
    deliver("s1", "m1"),
    ...step("s1", "claude-sonnet-5-5", [10, 20, 0, 0, 0]),
    bare("session.execution.succeeded", "s1"),
    // A run nobody prompted, in a session no event has placed yet.
    bare("session.execution.started", "s2"),
    ...step("s2", "claude-sonnet-5-5", [1, 2, 0, 0, 0]),
    bare("session.execution.succeeded", "s2"),
  ];
  assert.deepEqual(
    run.flatMap((e) => home.event(e)),
    [],
  );
  const recorded = run.flatMap((e) => project.event(e));
  assert.deepEqual(
    recorded.map((p) => `${p.session_id} ${p.hook_event_name}`),
    ["s1 UserPromptSubmit", "s1 Stop", "s2 AgentRunStart", "s2 Stop"],
  );
  assert.equal(recorded[1].agent_usage?.input, 10);
  assert.equal(recorded[3].agent_usage?.output, 2);
});

test("a session waiting to be placed keeps its latest run whole", () => {
  const t = new Tracker(DIR);
  // Many runs with no step, so nothing says where the session is.
  for (let i = 0; i < 40; i++) {
    t.event(bare("session.execution.started", "s1"));
    t.event(bare("session.execution.succeeded", "s1"));
  }
  t.event(bare("session.execution.started", "s1"));
  const placed = step("s1", "m", [5, 0, 0, 0, 0]).flatMap((e) => t.event(e));
  const end = t.event(bare("session.execution.succeeded", "s1"));
  assert.ok(placed.length <= 50);
  assert.equal(placed.at(-1)?.hook_event_name, "AgentRunStart");
  assert.deepEqual(names(end), ["Stop"]);
  assert.equal(end[0].agent_usage?.input, 5);
});

test("a tool call places its session, after the run start that was waiting", () => {
  const t = new Tracker(DIR);
  assert.deepEqual(t.event(bare("session.execution.started", "s1")), []);
  assert.deepEqual(names(t.toolFinished(tool("s1", "c1"))), ["AgentRunStart", "PostToolUse"]);
  assert.deepEqual(names(t.event(bare("session.execution.succeeded", "s1"))), ["Stop"]);
});

test("a tool call that beats its run's start waits for it", () => {
  const c = clock();
  const t = new Tracker(DIR, c.now);
  t.event(enqueue("s1", "m1", "go"));
  // The tool hook ran before the event stream delivered the run's start and the prompt.
  assert.deepEqual(t.toolFinished(tool("s1", "c1")), []);
  assert.deepEqual(t.event(bare("session.execution.started", "s1")), []);
  assert.deepEqual(names(t.event(deliver("s1", "m1"))), ["UserPromptSubmit", "PostToolUse"]);
  // Inside an open run, a tool call goes out at once.
  assert.deepEqual(names(t.toolFinished(tool("s1", "c2"))), ["PostToolUse"]);
});

test("a held tool call is sent before the run's end, or on its own if no start comes", () => {
  const c = clock();
  const t = new Tracker(DIR, c.now);
  t.event(ev("session.step.started", { sessionID: "s1", model: { id: "m" } }));
  assert.deepEqual(t.toolFinished(tool("s1", "c1")), []);
  assert.deepEqual(names(t.event(bare("session.execution.succeeded", "s1"))), ["PostToolUse", "Stop"]);

  assert.deepEqual(t.toolFinished(tool("s1", "c2")), []);
  c.advance(TOOL_HOLD_MS - 1);
  assert.deepEqual(t.overdue(), []);
  c.advance(1);
  assert.deepEqual(names(t.overdue()), ["PostToolUse"]);
  assert.deepEqual(t.overdue(), []);

  assert.deepEqual(t.toolFinished(tool("s1", "c3")), []);
  assert.deepEqual(names(t.overdue(true)), ["PostToolUse"]);
});

test("edit tools send the text to count, nothing else", () => {
  const c = clock();
  const t = new Tracker("/work/app", c.now);
  t.event(ev("session.execution.started", { sessionID: "s1" }, "/work/app"));
  t.toolStarted("call_1");
  c.advance(250);
  const [p] = t.toolFinished({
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

test("a failed edit sends no input, and a tool call is in the plugin's directory", () => {
  const t = new Tracker(DIR);
  t.event(ev("session.execution.started", { sessionID: "s1" }));
  const [p] = t.toolFinished({
    tool: "write",
    sessionID: "s1",
    id: "c",
    failed: true,
    input: { path: "/x", content: "y" },
  });
  assert.equal(p.tool_input, undefined);
  assert.equal(p.cwd, DIR);
  assert.equal(p.duration_ms, undefined);
});

test("secrets other than the prompt and written text never reach the payloads", () => {
  const t = new Tracker(DIR);
  const call = (id: string, name: string, input: object, extra: object = {}) =>
    t.toolFinished({ tool: name, sessionID: "ses_secret123", id, failed: false, input, ...extra } as never);
  const out = [
    ...t.event(ev("session.execution.started", { sessionID: "ses_secret123" })),
    ...call("1", "shell", { command: "rm -rf /secret && echo sk-live-secret", workdir: "/private_module" }),
    ...call("2", "read", { path: "/home/me/private_module/.env" }),
    ...call("3", "grep", { pattern: "hunter2" }),
    ...call("4", "mcp_vault_get", { key: "hunter2" }, { result: "sk-live-secret" }),
  ];
  assert.equal(out.length, 5);
  const json = JSON.stringify(out);
  for (const secret of ["sk-live-secret", "hunter2", "private_module", "rm -rf /secret"]) {
    assert.ok(!json.includes(secret), secret);
  }
  assert.ok(out.slice(1).every((p) => p.tool_input === undefined));
});
